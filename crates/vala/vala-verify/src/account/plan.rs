//! Whether a Verifier can complete within a history's limits at all.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use vala_verify_eval::evaluate_condition;
use vala_verify_history::{Admission, Extent, Fact};
use wyrd_spec::card::verifier::{
    Action, AgentCall, Check, DependsOn, InputSlot, PathSegment, Reference, ReferenceRoot,
    Requirement, Step, VerifierSpec,
};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    InputDeclaration, InvocationSettlement, Producer, RequirementDetails, RequirementOutcome,
    RequirementResult, StepResult, StepStatus,
};
use wyrd_spec::verification::state::ControlRecord;

use super::{declared_bytes, owed};

/// The length each fact follows.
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

/// The iterations members of a step run between them, and whether all of them
/// end it successfully.
#[derive(Clone, Copy)]
struct Iterations {
    /// The fewest there could be.
    least: u64,
    /// The most there could be.
    most: u64,
    /// Whether every member certainly succeeds.
    succeeds: bool,
}

impl Iterations {
    /// Those of one member that ends after `count`, successfully or not.
    fn ended(count: u32, succeeds: bool) -> Self {
        Self {
            least: count.into(),
            most: count.into(),
            succeeds,
        }
    }

    /// Those of `members` that each run these.
    fn times(self, members: u32) -> Self {
        Self {
            least: self.least.saturating_mul(members.into()),
            most: self.most.saturating_mul(members.into()),
            ..self
        }
    }

    /// Those of all of `members`.
    fn sum(members: impl Iterator<Item = Self>) -> Self {
        members.fold(Self::ended(0, true), |all, one| Self {
            least: all.least.saturating_add(one.least),
            most: all.most.saturating_add(one.most),
            succeeds: all.succeeds && one.succeeds,
        })
    }
}

/// What an execution certainly runs when every action it starts succeeds.
struct Plan<'a> {
    /// The Verifier.
    spec: &'a VerifierSpec,
    /// What it runs over.
    input: &'a Admission,
    /// How many Agents certainly run, when all that could would exceed the
    /// budget. Which of them run is then undecided, so none is among
    /// [`Self::steps`] or certainly succeeds, but those that otherwise would
    /// run do, or the budget is spent: nothing else keeps one from running.
    spent: Option<u32>,
    /// Each step whose members certainly run, and how many it has.
    steps: BTreeMap<&'a TaskId, (&'a Step, u32)>,
    /// The steps that certainly succeed, whose output others can read.
    answered: BTreeSet<&'a TaskId>,
    /// What freezing the items of every fanout that certainly starts records,
    /// without frame headers.
    frozen: Extent,
}

impl<'a> Plan<'a> {
    /// The plan of `spec` over `input`. A Verifier without an order of steps
    /// runs none.
    fn of(spec: &'a VerifierSpec, input: &'a Admission) -> Self {
        let mut plan = Self {
            spec,
            input,
            spent: None,
            steps: BTreeMap::new(),
            answered: BTreeSet::new(),
            frozen: Extent::default(),
        };
        plan.decide();
        let limits = spec.limits.as_ref();
        if let Some(budget) = limits.and_then(|limits| limits.max_agent_invocations)
            && plan.most() > u64::from(budget)
        {
            let certain = u32::try_from(plan.invocations()).unwrap_or(u32::MAX);
            plan.spent = Some(certain.min(budget));
            plan.decide();
        }
        plan
    }

    /// Decide every step once, each after those it follows. A fanout freezes
    /// its items before any member asks for the Agent budget, so one that
    /// starts records them even when that is spent. A repeat runs once before its
    /// `until` is read, so it runs however [`Self::iterations`] end it. Without
    /// a member nothing can fail.
    fn decide(&mut self) {
        self.steps.clear();
        self.answered.clear();
        self.frozen = Extent::default();
        let declared: BTreeMap<_, _> = self.spec.steps.iter().map(|it| (&it.id, it)).collect();
        let stages = self.spec.plan().map(|plan| plan.stages).unwrap_or_default();
        for id in stages.iter().flat_map(|stage| &stage.tasks) {
            if let Some(&step) = declared.get(id)
                && let Some(members) = self.members(step)
            {
                self.frozen = self.frozen.plus(self.freeze(step));
                let runs = self.spent.is_none() || !matches!(step.action, Action::Agent(_));
                if members == 0 || runs {
                    self.steps.insert(&step.id, (step, members));
                }
                if members == 0 || runs && self.iterations(step, members, &[]).succeeds {
                    self.answered.insert(&step.id);
                }
            }
        }
    }

    /// The iterations of the `members` of `step` that have every item value in
    /// `reads`, when every action succeeds. The `until` of a repeat ends a
    /// member at the first iteration it holds or cannot be read, or after the
    /// last. A value the run computes might do any of these.
    fn iterations(&self, step: &Step, members: u32, reads: &[&Reference]) -> Iterations {
        let Some(repeat) = &step.repeat else {
            return Iterations::ended(1, true).times(members);
        };
        let (until, last) = (&repeat.until, repeat.max_iterations);
        let path = &until.path.path;
        let holds = |value: &Value| evaluate_condition(value, &until.operator, &until.expected);
        // One value for every iteration of a member.
        let fixed = |value: Option<&Value>| match value.map(holds) {
            Some(Ok(true)) => Iterations::ended(1, true),
            Some(Ok(false)) => Iterations::ended(last, false),
            Some(Err(_)) | None => Iterations::ended(1, false),
        };
        let empty = |id: &TaskId| self.answer(id).is_some_and(|(_, members)| members == 0);
        // No history holds more members or iterations than facts.
        let limit = u32::try_from(Extent::LIMIT.facts).unwrap_or(u32::MAX);
        let unknown = Iterations {
            least: 1,
            most: last.into(),
            succeeds: false,
        };
        let each = match &until.path.root {
            ReferenceRoot::Item => {
                if let Some(items) = self.items(step) {
                    let items = items.into_iter().filter(|item| has(item, reads));
                    return Iterations::sum(items.map(|item| fixed(select(item, path))));
                }
                unknown
            }
            ReferenceRoot::ItemIndex if step.foreach.is_some() => {
                let at = |at: u32| fixed(Some(&Value::from(at)));
                if let Some(items) = self.items(step) {
                    let items = (0..).zip(items).filter(|(_, item)| has(item, reads));
                    return Iterations::sum(items.map(|(index, _)| at(index)));
                }
                let read = members.min(limit);
                let rest = unknown.times(members - read);
                let rest = (members > read).then_some(rest);
                return Iterations::sum((0..read).map(at).chain(rest));
            }
            ReferenceRoot::Input(_) => self
                .supplied(&until.path)
                .map_or(unknown, |value| fixed(select(value, path))),
            ReferenceRoot::IterationIndex => (0..last.min(limit))
                .find_map(|at| match holds(&Value::from(at)) {
                    Ok(false) => None,
                    ended => Some(Iterations::ended(at + 1, ended.is_ok())),
                })
                .unwrap_or(Iterations::ended(last, false)),
            ReferenceRoot::StepOutput(id) if empty(id) => {
                fixed(select(&Value::Array(Vec::new()), path))
            }
            ReferenceRoot::StepStatus(id) if empty(id) => fixed(Some(&Value::from("succeeded"))),
            _ => unknown,
        };
        each.times(members)
    }

    /// How many members `step` certainly starts once everything before it
    /// settled, or `None` when it might not run: it has a condition or
    /// alternatives, or reads something that might not be there. The steps it
    /// only follows need not succeed, or even run, and an empty fanout starts
    /// whatever its members would read.
    fn members(&self, step: &Step) -> Option<u32> {
        if step.when.is_some() || !matches!(step.depends_on, DependsOn::After(_)) {
            return None;
        }
        let members = match &step.foreach {
            None => 1,
            Some(foreach) if foreach.items.is_none() => foreach.count.unwrap_or(0),
            Some(foreach) => {
                let members = u32::try_from(self.items(step)?.len()).ok()?;
                if foreach.max_items.is_some_and(|most| members > most) {
                    return None;
                }
                members
            }
        };
        if members == 0 {
            return Some(0);
        }
        let reads = match &step.action {
            // JSON is no evidence to extract from.
            Action::Extract {
                from: Some(from), ..
            } if self.supplied(from).is_some() => return None,
            Action::Extract { from, .. } => from.iter().collect(),
            Action::Agent(call) => reads(call),
            Action::Code(call) => call.inputs.values().collect(),
            Action::Approval { .. } => Vec::new(),
        };
        // One member without its values keeps every member from running.
        (self.resolving(&reads, Some(step), members) == Some(members)).then_some(members)
    }

    /// The items `step` fans out over, when the array was supplied.
    fn items(&self, step: &Step) -> Option<Vec<&'a Value>> {
        let reference = step.foreach.as_ref()?.items.as_ref()?;
        items(self.supplied(reference)?, &reference.path)
    }

    /// How many of the `members` of `step`, or of the one invocation of a
    /// whole-Verifier check, certainly have a value for all of `references`;
    /// `None` when one that does not read the item might have none.
    fn resolving(
        &self,
        references: &[&Reference],
        step: Option<&Step>,
        members: u32,
    ) -> Option<u32> {
        let mut shared = references.iter().filter(|it| !of_item(it));
        if !shared.all(|shared| self.resolves(shared, step)) {
            return None;
        }
        self.having(references, step, members)
    }

    /// How many of the `members` of `step` have a value for each of
    /// `references` that reads the item; `None` when its items are unknown.
    fn having(&self, references: &[&Reference], step: Option<&Step>, members: u32) -> Option<u32> {
        if !references.iter().any(|it| of_item(it)) {
            return Some(members);
        }
        let items = self.items(step?)?;
        u32::try_from(items.iter().filter(|item| has(item, references)).count()).ok()
    }

    /// The step `id` and how many members it has, when it certainly succeeds.
    fn answer(&self, id: &TaskId) -> Option<(&'a Step, u32)> {
        let step = self.steps.get(id).copied();
        step.filter(|_| self.answered.contains(id))
    }

    /// The JSON input `reference` starts from, when it was supplied.
    fn supplied(&self, reference: &Reference) -> Option<&'a Value> {
        match self.input.inputs.get(reference.slot()?)? {
            InputDeclaration::Json { value } => Some(value),
            _ => None,
        }
    }

    /// Whether `reference`, read by every invocation of `step` or by a
    /// whole-Verifier check, certainly has a value. One to the item depends
    /// on the member, which [`Self::resolving`] decides. An output or a named
    /// publication takes a step that succeeded; a status, a collection and,
    /// unless its fanout is empty, a verdict are there however it settled.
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
            ReferenceRoot::StepOutput(id) => self.answer(id).is_some_and(|(step, members)| {
                let member = match reference.path.as_slice() {
                    [PathSegment::Index(at)] => *at < members as usize,
                    [PathSegment::Wildcard] => true,
                    _ => false,
                };
                whole || step.foreach.is_some() && member
            }),
            ReferenceRoot::StepVerdict { step: id, .. } => {
                let read = self.spec.steps.iter().find(|step| step.id == *id);
                !own(id)
                    && read.is_some_and(|step| match &step.foreach {
                        None => true,
                        Some(foreach) if foreach.items.is_none() => foreach.count > Some(0),
                        Some(_) => self.items(step).is_some_and(|items| !items.is_empty()),
                    })
            }
            ReferenceRoot::StepPublications { step: id, name } => {
                let single = |(step, _): (&Step, u32)| step.foreach.is_none();
                !own(id) && (name.is_none() || self.answer(id).is_some_and(single))
            }
            ReferenceRoot::StepStatus(_)
            | ReferenceRoot::RequirementId
            | ReferenceRoot::RequirementStatement => true,
            ReferenceRoot::ItemIndex => step.is_some_and(|step| step.foreach.is_some()),
            ReferenceRoot::IterationIndex => step.is_some_and(|step| step.repeat.is_some()),
            ReferenceRoot::IterationPrevious => {
                whole && step.is_some_and(|step| step.repeat.is_some())
            }
            ReferenceRoot::Item | ReferenceRoot::IterationOutput => false,
        }
    }

    /// How many times the `members` of `step`, which run `iterations` between
    /// them, certainly run the check of `requirement`; one that lacks a value
    /// settles without running.
    fn checks(
        &self,
        requirement: &Requirement,
        step: Option<&Step>,
        members: u32,
        iterations: u64,
    ) -> u64 {
        let reads = match &requirement.check {
            Check::Agent(_) if self.spent.is_some() => return 0,
            Check::Assert { path, each, .. } => path.iter().chain(each).collect(),
            Check::Trace(trace) => vec![&trace.on],
            Check::Agent(check) => reads(&check.call),
            Check::Code(check) => check.call.inputs.values().collect(),
            Check::Drift(_) => Vec::new(),
        };
        let Some(members) = self.resolving(&reads, step, members) else {
            return 0;
        };
        match step {
            Some(step) if reads.iter().any(|it| of_item(it)) => {
                self.iterations(step, members, &reads).least
            }
            _ => iterations,
        }
    }

    /// Every check that certainly runs, with the step it belongs to and how
    /// many times it does: once for each certain iteration of a member.
    fn requirements(&self) -> impl Iterator<Item = (&'a Requirement, Option<&'a Step>, u64)> {
        self.steps
            .values()
            .flat_map(|&(step, members)| {
                let iterations = self.iterations(step, members, &[]).least;
                let requirements = step.requirements.iter();
                requirements.map(move |it| (it, Some(step), members, iterations))
            })
            .chain(self.spec.requirements.iter().map(|it| (it, None, 1, 1)))
            .map(|(requirement, step, members, iterations)| {
                let times = self.checks(requirement, step, members, iterations);
                (requirement, step, times)
            })
            .filter(|(_, _, times)| *times > 0)
    }

    /// The most Agent invocations the Verifier could make: every action, with
    /// its retries, and every check of each iteration there could be, except
    /// where a supplied value it reads is missing.
    fn most(&self) -> u64 {
        let steps = self.spec.steps.iter().map(|step| {
            let members = step.foreach.as_ref().map_or(1, |foreach| {
                let supplied = self.items(step).map(|items| items.len());
                let supplied = supplied.and_then(|it| u32::try_from(it).ok());
                let declared = foreach.count.or(foreach.max_items);
                supplied.or(declared).unwrap_or(u32::MAX)
            });
            let iterations = self.iterations(step, members, &[]).most;
            let action = match step.action {
                Action::Agent(_) => iterations.saturating_mul(1 + u64::from(step.retries)),
                _ => 0,
            };
            let checks = self.judged(&step.requirements).map(|reads| {
                if !reads.iter().any(|it| of_item(it)) {
                    return iterations;
                }
                let members = self.having(&reads, Some(step), members).unwrap_or(members);
                self.iterations(step, members, &reads).most
            });
            checks.fold(action, u64::saturating_add)
        });
        let whole = self.judged(&self.spec.requirements).count() as u64;
        steps.fold(whole, u64::saturating_add)
    }

    /// What each Agent check among `requirements` reads, unless a supplied
    /// input lacks it: the check then settles without spending the budget.
    fn judged(&self, requirements: &'a [Requirement]) -> impl Iterator<Item = Vec<&'a Reference>> {
        let lacks = |it: &Reference| {
            let supplied = self.supplied(it);
            supplied.is_some_and(|value| select(value, &it.path).is_none())
        };
        let checks = requirements.iter().filter_map(|it| match &it.check {
            Check::Agent(check) => Some(reads(&check.call)),
            _ => None,
        });
        checks.filter(move |reads| !reads.iter().any(|it| lacks(it)))
    }

    /// Every step whose action certainly runs, and how many times it does: once
    /// for each certain iteration of a member.
    fn actions(&self) -> impl Iterator<Item = (&'a Step, u64)> {
        self.steps
            .values()
            .map(|&(step, members)| (step, self.iterations(step, members, &[]).least))
    }

    /// Agent invocations that certainly run.
    fn invocations(&self) -> u64 {
        let actions = self
            .actions()
            .filter(|(step, _)| matches!(step.action, Action::Agent(_)));
        let checks = self.requirements();
        let checks = checks.filter(|(it, ..)| matches!(it.check, Check::Agent(_)));
        actions
            .map(|(_, times)| times)
            .chain(checks.map(|(_, _, times)| times))
            .fold(0, u64::saturating_add)
    }

    /// What freezing the items of `step` records, without frame headers;
    /// nothing unless it fans out over a supplied array. None is copied.
    fn freeze(&self, step: &Step) -> Extent {
        let Some(items) = self.items(step) else {
            return Extent::default();
        };
        // Every item but the first follows a comma.
        let commas = (items.len() as u64).saturating_sub(1);
        let encoded = items.iter().filter_map(|item| Extent::encoded(item).ok());
        let control = Extent::encoded(&Fact::Control(Cow::Owned(ControlRecord::Items {
            step: step.id.clone(),
            items: Vec::new(),
        })));
        Extent {
            bytes: PREFIX + control.unwrap_or(0) + commas + encoded.sum::<u64>(),
            facts: 1,
        }
    }

    /// The least one Agent invocation records and has the outcome repeat,
    /// whichever of the Verifier's Agents makes it: one that might not run
    /// can still spend the budget of one that otherwise would.
    fn cheapest(&self) -> (Extent, Extent) {
        let steps = self.spec.steps.iter();
        let actions = steps
            .clone()
            .filter(|step| matches!(step.action, Action::Agent(_)));
        let checks = steps
            .flat_map(|step| step.requirements.iter().map(move |it| (it, Some(step))))
            .chain(self.spec.requirements.iter().map(|it| (it, None)))
            .filter(|(it, _)| matches!(it.check, Check::Agent(_)));
        let less = |one: Extent, other: Extent| Extent {
            bytes: one.bytes.min(other.bytes),
            facts: one.facts.min(other.facts),
        };
        actions
            .map(action)
            .chain(checks.map(|(requirement, step)| check(requirement, step)))
            .reduce(|one, other| (less(one.0, other.0), less(one.1, other.1)))
            .unwrap_or_default()
    }

    /// The least all of it records and has the outcome repeat. One revision
    /// of everything takes the fewest frame headers it can be recorded with.
    fn least(&self) -> Extent {
        let actions = self.actions().map(|(step, times)| (action(step), times));
        let checks = self
            .requirements()
            .map(|(requirement, step, times)| (check(requirement, step), times));
        let agents = self.spent.map(|count| (self.cheapest(), count.into()));
        let nothing = Extent::default();
        let (recorded, repeated) = actions.chain(checks).chain(agents).fold(
            (self.frozen, nothing),
            |(recorded, repeated), ((one, again), times)| {
                (
                    recorded.plus(one.times(times)),
                    repeated.plus(again.times(times)),
                )
            },
        );
        if recorded == nothing {
            return nothing;
        }
        // The payload already has the one prefix `fact` adds.
        let framed = Extent {
            facts: recorded.facts,
            ..Extent::fact(recorded.bytes.saturating_sub(PREFIX))
        };
        framed.plus(repeated)
    }
}

/// The least one member of `step` records, without frame headers, and has the
/// outcome repeat. An approval is also recorded when it is reached.
fn action(step: &Step) -> (Extent, Extent) {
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
    let (recorded, repeated) = invocation(&step.id, Some(step), &answered);
    let reached = Extent {
        bytes: 0,
        facts: u64::from(matches!(step.action, Action::Approval { .. })),
    };
    (recorded.plus(reached), repeated)
}

/// The least one run of the check of `requirement`, which belongs to `step`
/// or to the whole Verifier, records, without frame headers, and has the
/// outcome repeat.
fn check(requirement: &Requirement, step: Option<&Step>) -> (Extent, Extent) {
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
    invocation(&requirement.id, step, &judged)
}

/// What an Agent call reads. A fixed Artifact is attached before anything
/// runs, so it reads nothing.
fn reads(call: &AgentCall) -> Vec<&Reference> {
    let mounted = call.workspace.values().filter_map(|it| it.reference());
    call.inputs.values().chain(mounted).collect()
}

/// The first item and iteration of `step`, where it has any.
fn instance(step: Option<&Step>) -> (Option<u32>, Option<u32>) {
    (
        step.and_then(|step| step.foreach.as_ref()).map(|_| 0),
        step.and_then(|step| step.repeat.as_ref()).map(|_| 0),
    )
}

/// What one invocation of `block` that ended with `settlement` at once
/// records, without frame headers, and what the outcome repeats of it;
/// nothing when it does not encode, which its own capture refuses.
fn invocation(
    block: &TaskId,
    step: Option<&Step>,
    settlement: &InvocationSettlement,
) -> (Extent, Extent) {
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
    })
    .unwrap_or(0);
    let recorded = Extent {
        bytes: 2 * PREFIX + began.unwrap_or(0) + settled,
        facts: 2,
    };
    let repeated = Extent {
        bytes: settled,
        facts: 0,
    };
    (recorded, repeated)
}

/// Whether `reference` reads the item of a fanout.
fn of_item(reference: &Reference) -> bool {
    reference.root == ReferenceRoot::Item
}

/// Whether `item` has a value for each of `references` that reads it.
fn has(item: &Value, references: &[&Reference]) -> bool {
    let mut own = references.iter().filter(|it| of_item(it));
    own.all(|own| select(item, &own.path).is_some())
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
