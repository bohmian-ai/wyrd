//! Whether a Verifier can complete within a history's limits at all.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use vala_verify_history::{Admission, Extent, Fact};
use wyrd_spec::card::verifier::{
    Action, Check, DependsOn, InputSlot, PathSegment, Reference, ReferenceRoot, Requirement, Step,
    VerifierSpec, WorkspaceSource,
};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    InputDeclaration, InvocationSettlement, Producer, RequirementDetails, RequirementOutcome,
    RequirementResult, StepResult, StepStatus,
};
use wyrd_spec::verification::state::ControlRecord;

use super::{declared_bytes, owed};

/// The length each fact follows; the frames facts share are not counted.
const PREFIX: u64 = size_of::<u64>() as u64;

/// Whether `spec` over `input`, whose revision takes `recorded`, could
/// complete within a history's limits if every action and check it certainly
/// runs answered the least there is at once.
pub(crate) fn possible(spec: &VerifierSpec, input: &Admission, recorded: Extent) -> bool {
    recorded
        .plus(owed(declared_bytes(spec)))
        .plus(Plan::of(spec, input).least())
        .fits(Extent::ORDINARY)
}

/// What an execution certainly runs when every action it starts succeeds.
struct Plan<'a> {
    /// The Verifier.
    spec: &'a VerifierSpec,
    /// What it runs over.
    input: &'a Admission,
    /// Whether every Agent it certainly runs is within its budget; none
    /// counts otherwise, since which of them run is then undecided.
    agents: bool,
    /// Each step that certainly runs, and how many members it has.
    steps: BTreeMap<&'a TaskId, (&'a Step, u32)>,
}

impl<'a> Plan<'a> {
    /// The plan of `spec` over `input`. A Verifier without an order of steps
    /// runs none.
    fn of(spec: &'a VerifierSpec, input: &'a Admission) -> Self {
        let mut plan = Self {
            spec,
            input,
            agents: true,
            steps: BTreeMap::new(),
        };
        plan.decide();
        let budget = spec
            .limits
            .as_ref()
            .and_then(|limits| limits.max_agent_invocations);
        if budget.is_some_and(|budget| plan.invocations() > u64::from(budget)) {
            plan.agents = false;
            plan.steps.clear();
            plan.decide();
        }
        plan
    }

    /// Decide every step once, each after those it follows.
    fn decide(&mut self) {
        let declared: BTreeMap<_, _> = self.spec.steps.iter().map(|it| (&it.id, it)).collect();
        let stages = self.spec.plan().map(|plan| plan.stages).unwrap_or_default();
        for id in stages.iter().flat_map(|stage| &stage.tasks) {
            if let Some(&step) = declared.get(id)
                && let Some(members) = self.members(step)
            {
                self.steps.insert(&step.id, (step, members));
            }
        }
    }

    /// How many members `step` certainly runs once everything before it
    /// succeeded, or `None` when it might not run: it has a condition or
    /// alternatives, follows a step that might not run, or reads something
    /// that might not be there.
    fn members(&self, step: &Step) -> Option<u32> {
        let runs = step.when.is_none()
            && matches!(step.depends_on, DependsOn::After(_))
            && (self.agents || !matches!(step.action, Action::Agent(_)))
            && step
                .prerequisites()
                .into_iter()
                .all(|id| self.steps.contains_key(id));
        let reads = match &step.action {
            Action::Extract { from, .. } => from
                .iter()
                .all(|from| self.resolves(from, Some(step)) && self.supplied(from).is_none()),
            Action::Agent(call) => {
                self.resolve(call.inputs.values(), Some(step))
                    && self.mounts(call.workspace.values(), Some(step))
            }
            Action::Code(call) => self.resolve(call.inputs.values(), Some(step)),
            Action::Approval { .. } => true,
        };
        if !runs || !reads {
            return None;
        }
        let Some(foreach) = &step.foreach else {
            return Some(1);
        };
        let Some(items) = &foreach.items else {
            return Some(foreach.count.unwrap_or(0));
        };
        let items = self::items(self.supplied(items)?, &items.path)?;
        let members = u32::try_from(items.len()).ok()?;
        foreach
            .max_items
            .is_none_or(|most| members <= most)
            .then_some(members)
    }

    /// Whether every workspace source certainly has a value; a fixed
    /// Artifact is attached before anything runs.
    fn mounts<'r>(
        &self,
        mut sources: impl Iterator<Item = &'r WorkspaceSource>,
        step: Option<&Step>,
    ) -> bool {
        sources.all(|source| {
            source
                .reference()
                .is_none_or(|reference| self.resolves(reference, step))
        })
    }

    /// Whether all of `references` certainly have a value.
    fn resolve<'r>(
        &self,
        mut references: impl Iterator<Item = &'r Reference>,
        step: Option<&Step>,
    ) -> bool {
        references.all(|reference| self.resolves(reference, step))
    }

    /// The JSON input `reference` starts from, when it was supplied.
    fn supplied(&self, reference: &Reference) -> Option<&'a Value> {
        match self.input.inputs.get(reference.slot()?)? {
            InputDeclaration::Json { value } => Some(value),
            _ => None,
        }
    }

    /// Whether `reference`, read by an invocation of `step` or by a
    /// whole-Verifier check, certainly has a value.
    fn resolves(&self, reference: &Reference, step: Option<&Step>) -> bool {
        let whole = reference.path.is_empty();
        let own = |id: &TaskId| step.is_some_and(|step| step.id == *id);
        match &reference.root {
            ReferenceRoot::Input(slot) => {
                if let Some(value) = self.supplied(reference) {
                    return select(value, &reference.path).is_some();
                }
                let declared = self.spec.inputs.get(slot);
                let deferred = declared.is_some_and(InputSlot::is_deferred);
                whole && (deferred || self.input.inputs.contains_key(slot))
            }
            ReferenceRoot::StepOutput(id) if own(id) => whole,
            ReferenceRoot::StepOutput(id) => self.steps.get(id).is_some_and(|(step, members)| {
                let member = match reference.path.as_slice() {
                    [PathSegment::Index(at)] => *at < *members as usize,
                    [PathSegment::Wildcard] => true,
                    _ => false,
                };
                whole || step.foreach.is_some() && member
            }),
            ReferenceRoot::StepVerdict { step: id, .. } => {
                !own(id) && self.steps.get(id).is_some_and(|(_, members)| *members > 0)
            }
            ReferenceRoot::StepPublications { step: id, name } => {
                !own(id)
                    && self
                        .steps
                        .get(id)
                        .is_some_and(|(step, _)| name.is_none() || step.foreach.is_none())
            }
            ReferenceRoot::StepStatus(_)
            | ReferenceRoot::RequirementId
            | ReferenceRoot::RequirementStatement => true,
            ReferenceRoot::Item => {
                let items =
                    |step: &Step| step.foreach.as_ref().is_some_and(|it| it.items.is_some());
                whole && step.is_some_and(items)
            }
            ReferenceRoot::ItemIndex => step.is_some_and(|step| step.foreach.is_some()),
            ReferenceRoot::IterationIndex => step.is_some_and(|step| step.repeat.is_some()),
            ReferenceRoot::IterationPrevious => {
                whole && step.is_some_and(|step| step.repeat.is_some())
            }
            ReferenceRoot::IterationOutput => false,
        }
    }

    /// Whether the check of `requirement`, a requirement of `step` or of the
    /// whole Verifier, certainly runs.
    fn checks(&self, requirement: &Requirement, step: Option<&Step>) -> bool {
        match &requirement.check {
            Check::Assert { path, each, .. } => self.resolve(path.iter().chain(each), step),
            Check::Trace(trace) => self.resolves(&trace.on, step),
            Check::Agent(check) => {
                self.agents
                    && self.resolve(check.call.inputs.values(), step)
                    && self.mounts(check.call.workspace.values(), step)
            }
            Check::Code(check) => self.resolve(check.call.inputs.values(), step),
            Check::Drift(_) => true,
        }
    }

    /// Every check that certainly runs, with the step it belongs to and how
    /// many times it does.
    fn requirements(&self) -> impl Iterator<Item = (&'a Requirement, Option<&'a Step>, u32)> {
        self.steps
            .values()
            .flat_map(|&(step, members)| {
                let requirements = step.requirements.iter();
                requirements.map(move |requirement| (requirement, Some(step), members))
            })
            .chain(self.spec.requirements.iter().map(|it| (it, None, 1)))
            .filter(|(requirement, step, _)| self.checks(requirement, *step))
    }

    /// Agent invocations that certainly run.
    fn invocations(&self) -> u64 {
        let steps = self.steps.values();
        let actions = steps.filter(|(step, _)| matches!(step.action, Action::Agent(_)));
        let checks = self.requirements();
        let checks = checks.filter(|(it, ..)| matches!(it.check, Check::Agent(_)));
        actions
            .map(|(_, members)| u64::from(*members))
            .chain(checks.map(|(_, _, times)| u64::from(times)))
            .sum()
    }

    /// What freezing the items of every fanout that certainly runs over a
    /// supplied array records, in batches others share. None is copied.
    fn frozen(&self) -> Extent {
        let frozen = self.steps.values().filter_map(|(step, _)| {
            let reference = step.foreach.as_ref()?.items.as_ref()?;
            let items = items(self.supplied(reference)?, &reference.path)?;
            // Every item but the first follows a comma.
            let commas = (items.len() as u64).saturating_sub(1);
            let encoded = items.iter().filter_map(|item| Extent::encoded(item).ok());
            let control = Extent::encoded(&Fact::Control(Cow::Owned(ControlRecord::Items {
                step: step.id.clone(),
                items: Vec::new(),
            })));
            Some(Extent {
                bytes: PREFIX + control.unwrap_or(0) + commas + encoded.sum::<u64>(),
                facts: 1,
            })
        });
        frozen.fold(Extent::default(), Extent::plus)
    }

    /// The least all of it records and has the outcome repeat.
    fn least(&self) -> Extent {
        let actions = self.steps.values().map(|&(step, members)| {
            let answered = InvocationSettlement::Action {
                result: Box::new(StepResult {
                    id: step.id.clone(),
                    status: StepStatus::Succeeded,
                    output: Some(Value::from(0)),
                    attempts: 1,
                    duration_ms: 0,
                    reason: None,
                    provenance: None,
                    tool_calls: Vec::new(),
                }),
                sources: BTreeSet::new(),
            };
            // An approval is also recorded when it is reached.
            let reached = u64::from(matches!(step.action, Action::Approval { .. }));
            let once = invocation(&step.id, Some(step), &answered);
            once.plus(Extent {
                bytes: 0,
                facts: reached,
            })
            .times(members.into())
        });
        let checks = self.requirements().map(|(requirement, step, times)| {
            let (item, iteration) = instance(step);
            let judged = InvocationSettlement::Requirement {
                result: Box::new(RequirementDetails {
                    result: RequirementResult {
                        id: requirement.id.clone(),
                        step: step.map(|step| step.id.clone()),
                        item_index: item,
                        iteration_index: iteration,
                        statement: requirement.statement.clone(),
                        outcome: RequirementOutcome::Passed,
                        reason: String::new(),
                        actual: None,
                        citations: Vec::new(),
                        rejected_citations: Vec::new(),
                        data: None,
                        detail: None,
                    },
                    check: requirement.check.clone(),
                    provenance: None,
                    tool_calls: Vec::new(),
                }),
            };
            invocation(&requirement.id, step, &judged).times(times.into())
        });
        actions.chain(checks).fold(self.frozen(), Extent::plus)
    }
}

/// The first item and iteration of `step`, where it has any.
fn instance(step: Option<&Step>) -> (Option<u32>, Option<u32>) {
    (
        step.and_then(|step| step.foreach.as_ref()).map(|_| 0),
        step.and_then(|step| step.repeat.as_ref()).map(|_| 0),
    )
}

/// What one invocation of `block` that ended with `settlement` at once takes
/// in a batch others share, and has the outcome repeat; nothing when it does
/// not encode, which its own capture refuses.
fn invocation(block: &TaskId, step: Option<&Step>, settlement: &InvocationSettlement) -> Extent {
    let (item_index, iteration_index) = instance(step);
    let began = Extent::encoded(&Fact::Began {
        sequence: 1,
        producer: Cow::Owned(Producer {
            step_id: block.clone(),
            item_index,
            iteration_index,
            attempt: 1,
        }),
    });
    let settled = Extent::encoded(&Fact::Settled {
        sequence: 1,
        settlement: Cow::Borrowed(settlement),
    });
    Extent {
        bytes: 2 * PREFIX + began.unwrap_or(0) + 2 * settled.unwrap_or(0),
        facts: 2,
    }
}

/// What `path` selects in `value`, if all of it is there; below a wildcard,
/// the array it covers.
fn select<'v>(value: &'v Value, path: &[PathSegment]) -> Option<&'v Value> {
    let Some((segment, rest)) = path.split_first() else {
        return Some(value);
    };
    match segment {
        PathSegment::Field(name) => select(value.get(name)?, rest),
        PathSegment::Index(at) => select(value.get(at)?, rest),
        PathSegment::Wildcard => value
            .as_array()?
            .iter()
            .all(|item| select(item, rest).is_some())
            .then_some(value),
    }
}

/// The items of the array `path` selects in `value`, if all of it is there: a
/// wildcard makes one array of what the rest selects in every item, and what a
/// later wildcard makes is flattened into it.
fn items<'v>(value: &'v Value, path: &[PathSegment]) -> Option<Vec<&'v Value>> {
    let wildcard = |path: &[PathSegment]| path.iter().position(|it| *it == PathSegment::Wildcard);
    let Some(at) = wildcard(path) else {
        return Some(select(value, path)?.as_array()?.iter().collect());
    };
    let (covered, rest) = (select(value, &path[..at])?.as_array()?, &path[at + 1..]);
    if wildcard(rest).is_none() {
        return covered.iter().map(|item| select(item, rest)).collect();
    }
    let mut flattened = Vec::new();
    for item in covered {
        flattened.extend(items(item, rest)?);
    }
    Some(flattened)
}
