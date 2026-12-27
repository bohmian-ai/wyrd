//! One step's members: fanout items, repeat iterations and their aggregate.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::card::verifier::{Action, DependsOn, Step, VerifierSpec};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::{
    ExecutedRequirement, InputDeclaration, InvocationSettlement, ProducerInvocation, Speculation,
    StepResult, StepStatus,
};
use wyrd_spec::verification::state::{ApprovalOccurrence, ControlRecord};

use super::VerificationGraph;
use super::attempts::{reported, sources, unrun};
use super::binding::{bindings, condition, extracts_pull_request, json, pull_request_source};
use super::judgment::missing_requirements;
use super::progress::producer;
use super::readiness::{settled, withheld};
use super::scope::{Cause, Done, Frame, Iteration, Ledger, Missing, Scope, Settled, StepDone};
use super::tasks::{Prepared, Tasks};
use crate::block::{BoundJson, CallInput, CallValue, Retained};
use crate::checkpoints::{Checkpoints, Growth};
use crate::error::EngineError;

/// One member of a step: a fanout item, or the step's only member.
struct Member {
    /// The zero-based item, `None` without fanout.
    item: Option<u32>,
    /// The final invocation: the last iteration, with its outcome.
    last: StepDone,
    /// Every requirement instance across its iterations.
    requirements: Vec<ExecutedRequirement>,
    /// Every invocation attempt across its iterations.
    invocations: Vec<ProducerInvocation>,
}

/// The settled step from its `members` in item order.
///
/// Without fanout the step is its one member's final invocation. With
/// fanout it succeeds only when every member did, its output the members'
/// outputs in item order (`[]` for no member); a failed member fails the
/// step with that member's reason, and no partial aggregate is published.
///
/// # Errors
/// Returns busy when the fanout array or a shared member copy cannot fit.
fn aggregate(
    step: &Step,
    mut members: Vec<Member>,
    fanout: bool,
    elapsed: Duration,
) -> Result<StepDone, EngineError> {
    let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let requirements = members
        .iter()
        .flat_map(|member| member.requirements.iter().cloned())
        .collect();
    let invocations: Vec<ProducerInvocation> = members
        .iter()
        .flat_map(|member| member.invocations.iter().cloned())
        .collect();
    let attempts = u32::try_from(invocations.len()).unwrap_or(u32::MAX);
    if !fanout
        && members.len() == 1
        && let Some(member) = members.pop()
    {
        let mut done = member.last;
        done.result.attempts = attempts;
        done.result.duration_ms = duration_ms;
        done.requirements = requirements;
        done.invocations = invocations;
        return Ok(done);
    }
    let failed = members.iter().find_map(|member| match &member.last.state {
        Settled::NoOutput { .. } => Some(format!(
            "item {}: {}",
            member.item.unwrap_or_default(),
            member
                .last
                .result
                .reason
                .as_deref()
                .unwrap_or("the item failed")
        )),
        Settled::Succeeded { .. } => None,
    });
    let tool_calls = members
        .iter()
        .flat_map(|member| member.last.result.tool_calls.iter().cloned())
        .collect();
    let (status, output, state) = if let Some(reason) = failed.clone() {
        (
            StepStatus::Failed,
            None,
            Settled::NoOutput {
                status: StepStatus::Failed,
                gap: Missing::failed(reason),
            },
        )
    } else {
        let sources = members
            .iter()
            .flat_map(|member| sources(&member.last.state))
            .collect();
        let mut memory = members.iter().find_map(|member| match &member.last.state {
            Settled::Succeeded { output, .. } => output.memory.as_ref().map(ByteCharge::sibling),
            Settled::NoOutput { .. } => None,
        });
        if let Some(charge) = &mut memory {
            // The array and the individual roots coexist until each move.
            charge
                .try_grow(((members.len() + 1) * size_of::<Value>()) as u64)
                .map_err(|e| EngineError::Busy(e.to_string()))?;
        }
        let mut values = Vec::with_capacity(members.len());
        for member in members {
            if let Settled::Succeeded { output, .. } = member.last.state {
                let mut retained = Retained::take(output)?;
                values.push(retained.value);
                if let Some(member) = &mut retained.memory {
                    member.shrink(size_of::<Value>() as u64);
                }
                merge_memory(&mut memory, retained.memory);
            }
        }
        let output = Value::Array(values);
        (
            StepStatus::Succeeded,
            None,
            Settled::Succeeded {
                output: Arc::new(Retained {
                    value: output,
                    memory,
                }),
                sources,
            },
        )
    };
    Ok(StepDone {
        result: StepResult {
            id: step.id.clone(),
            status,
            output,
            attempts,
            duration_ms,
            reason: failed,
            provenance: None,
            tool_calls,
        },
        state,
        requirements,
        invocations,
        member: None,
        speculation: Speculation::None,
    })
}

/// Transfer an output's admission to the aggregate that now owns its buffers.
///
/// # Panics
/// Panics if one execution mixes process ledgers.
pub(super) fn merge_memory(held: &mut Option<ByteCharge>, incoming: Option<ByteCharge>) {
    if let Some(charge) = incoming {
        match held {
            Some(existing) => existing.merge(charge),
            None => *held = Some(charge),
        }
    }
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// Prepare one step.
    ///
    /// In order: an `any_succeeded` step none of whose candidates succeeded
    /// is skipped with their strongest gap; an ordinary `when` is decided
    /// before anything else binds, a false one skipping the step and a gap
    /// or unevaluable one skipping it with that cause; a speculative `when`
    /// whose guard steps are complete, or whose recorded disposition exists,
    /// decides the disposition, and withholds the step without a call unless
    /// it admits. A disposition decided here rather than restored is recorded
    /// through [`Self::control`] before the step's contribution is visible,
    /// on every path, so recovery reproduces it. Then `foreach.items` is frozen: the recorded items, else the
    /// resolved array, refused without a call when it is not an array or
    /// exceeds `max_items`. Every member's first bindings must resolve, or the
    /// step is skipped with the strongest gap. Otherwise every member runs.
    ///
    /// # Errors
    /// Returns [`EngineError::Capture`] when a requirement's actual value
    /// cannot be captured.
    ///
    /// # Panics
    /// Panics when `index` is not a declared step of `spec`.
    pub(super) fn step(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Ledger,
        index: usize,
        deadline: Instant,
    ) -> Result<Prepared<'_, Arc<Done>, EngineError>, EngineError> {
        let step = &spec.steps[index];
        let scope = Scope::new(evidence, ledger);
        let known = step
            .speculative
            .then(|| self.known_disposition(&scope, ledger, step))
            .flatten();
        // A disposition decided now, not restored, is recorded before the
        // step's contribution is exposed; without checkpoints nothing records.
        let record = match &known {
            Some((speculation, reason))
                if self.checkpoints.is_some() && self.disposition(&step.id).is_none() =>
            {
                Some(ControlRecord::Disposition {
                    step: step.id.clone(),
                    speculation: *speculation,
                    reason: reason.clone(),
                })
            }
            _ => None,
        };
        let expose = |done: StepDone| {
            let done = Arc::new(Done::Step(Box::new(done)));
            match record.clone() {
                None => Ok(Prepared::Settled(done)),
                Some(control) => {
                    let engine = self;
                    Ok(Prepared::Run(Box::pin(async move {
                        engine.control(&control).await?;
                        Ok(done)
                    })))
                }
            }
        };
        let settle = |status: StepStatus, gap: Missing, speculation: Speculation| {
            let mut done = unrun(step, gap, speculation);
            done.result.status = status;
            if let Settled::NoOutput {
                status: settled, ..
            } = &mut done.state
            {
                *settled = status;
            }
            done.requirements = missing_requirements(spec, &scope, &self.attached, index, &done);
            expose(done)
        };
        if let DependsOn::AnySucceeded { any_succeeded } = &step.depends_on
            && !any_succeeded
                .iter()
                .any(|candidate| matches!(scope.step(candidate), Some(Settled::Succeeded { .. })))
        {
            let gap = Missing::strongest(any_succeeded.iter().filter_map(|candidate| {
                match scope.step(candidate) {
                    Some(Settled::NoOutput { gap, .. }) => Some(gap.clone()),
                    _ => None,
                }
            }))
            .unwrap_or_else(|| Missing::failed("no candidate step succeeded"));
            return settle(StepStatus::Skipped, gap, Speculation::None);
        }
        let mut speculation = Speculation::None;
        if let Some(when) = &step.when {
            if step.speculative {
                match known {
                    None => speculation = Speculation::Pending,
                    Some((Speculation::Admitted, _)) => speculation = Speculation::Admitted,
                    Some((decided, reason)) => {
                        let (status, gap) = withheld(decided, &reason);
                        let invocations = self.attempted(&step.id, status, &reason);
                        let mut done = unrun(step, gap, decided);
                        done.result.status = status;
                        done.result.attempts = u32::try_from(invocations.len()).unwrap_or(u32::MAX);
                        done.invocations = invocations;
                        if let Settled::NoOutput {
                            status: settled, ..
                        } = &mut done.state
                        {
                            *settled = status;
                        }
                        done.requirements =
                            missing_requirements(spec, &scope, &self.attached, index, &done);
                        return expose(done);
                    }
                }
            } else {
                match condition(&scope, when, "when") {
                    Ok(true) => {}
                    Ok(false) => {
                        let gap = Missing {
                            cause: Cause::Skipped,
                            reason: format!("when `{}` was false", when.path),
                        };
                        return settle(StepStatus::Skipped, gap, speculation);
                    }
                    Err(gap) => return settle(gap.control_status(), gap, speculation),
                }
            }
        }
        let (members, freeze) = match step.foreach.as_ref() {
            None => (vec![None], None),
            Some(foreach) => match (&foreach.items, foreach.count) {
                (Some(items), _) => {
                    let resolved = match scope.resolve(items, None) {
                        Ok(resolved) => resolved,
                        Err(gap) => return settle(gap.control_status(), gap, speculation),
                    };
                    let selected = match &resolved.value {
                        CallValue::Json(value) => value.as_array(),
                        _ => None,
                    };
                    let (values, freeze) = match (self.frozen(&step.id), selected) {
                        (Some(frozen), _) => (frozen.clone(), None),
                        (None, Some(values)) => {
                            let values = values.clone();
                            let freeze = ControlRecord::Items {
                                step: step.id.clone(),
                                items: values.clone(),
                            };
                            (values, Some(freeze))
                        }
                        (None, _) => {
                            let gap = Missing::failed(format!("`{items}` is not an array"));
                            return settle(StepStatus::Failed, gap, speculation);
                        }
                    };
                    if let Some(max) = foreach.max_items.filter(|max| values.len() > *max as usize)
                    {
                        let gap = Missing::failed(format!(
                            "`{items}` holds {} items, more than max_items {max}",
                            values.len()
                        ));
                        return settle(StepStatus::Failed, gap, speculation);
                    }
                    let members = (0_u32..)
                        .zip(values)
                        .map(|(at, value)| {
                            Some((
                                at,
                                Some(CallInput {
                                    value: CallValue::Json(value.into()),
                                    sources: resolved.sources.clone(),
                                }),
                            ))
                        })
                        .collect();
                    (members, freeze)
                }
                (None, count) => (
                    (0..count.unwrap_or(0)).map(|at| Some((at, None))).collect(),
                    None,
                ),
            },
        };
        let first = |item: &Option<(u32, Option<CallInput>)>| Frame {
            item: item.clone(),
            iteration: step.repeat.as_ref().map(|_| Iteration {
                index: 0,
                previous: Value::Null,
                output: None,
            }),
            own: None,
        };
        let gaps: Vec<Missing> = members
            .iter()
            .filter_map(|item| {
                let scope = Scope::new(evidence, ledger).framed(first(item));
                bindings(&scope, &self.attached, step).err()
            })
            .collect();
        if let Some(gap) = Missing::strongest(gaps) {
            return settle(StepStatus::Skipped, gap, speculation);
        }
        let engine = self;
        let spec = Arc::clone(spec);
        let evidence = Arc::clone(evidence);
        let ledger = Arc::new(ledger.clone());
        Ok(Prepared::Run(Box::pin(async move {
            for control in record.iter().chain(&freeze) {
                engine.control(control).await?;
            }
            let started = Instant::now();
            let fanout = spec.steps[index].foreach.is_some();
            let (mut settled, mut awaiting) = (Vec::new(), Vec::new());
            for member in engine
                .members(&spec, &evidence, &ledger, index, members, deadline)
                .await?
            {
                match member {
                    Ok(member) => settled.push(member),
                    Err(occurrence) => awaiting.push(occurrence),
                }
            }
            if !awaiting.is_empty() {
                engine.reached(&awaiting).await?;
                return Ok(Arc::new(Done::Awaiting(awaiting)));
            }
            let mut done = aggregate(&spec.steps[index], settled, fanout, started.elapsed())?;
            done.speculation = speculation;
            Ok(Arc::new(Done::Step(Box::new(done))))
        })))
    }

    /// Run every member of step `index` concurrently, at most
    /// `foreach.concurrency` at once, returning them in item order.
    ///
    /// # Errors
    /// Returns the first orchestration failure a member returns; every other
    /// member is then dropped, except that a capacity refusal first lets
    /// every running member settle.
    ///
    /// # Panics
    /// Panics when `index` does not name a step of `spec`.
    async fn members(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Arc<Ledger>,
        index: usize,
        items: Vec<Option<(u32, Option<CallInput>)>>,
        deadline: Instant,
    ) -> Result<Vec<Result<Member, ApprovalOccurrence>>, EngineError> {
        let bound = spec.steps[index]
            .foreach
            .as_ref()
            .and_then(|foreach| foreach.concurrency)
            .map(|bound| Arc::new(Semaphore::new(bound as usize)));
        let mut running: Tasks<'_, usize, Result<Member, ApprovalOccurrence>, EngineError> =
            Tasks::default();
        let total = items.len();
        for (at, item) in items.into_iter().enumerate() {
            let (engine, spec, evidence, ledger, bound) = (
                self,
                Arc::clone(spec),
                Arc::clone(evidence),
                Arc::clone(ledger),
                bound.clone(),
            );
            running.push(
                at,
                Box::pin(async move {
                    let _held = match bound {
                        Some(bound) => bound.acquire_owned().await.ok(),
                        None => None,
                    };
                    engine
                        .member(&spec, &evidence, &ledger, index, item, deadline)
                        .await
                }),
            );
        }
        let mut members: Vec<(usize, Result<Member, ApprovalOccurrence>)> =
            Vec::with_capacity(total);
        while !running.is_empty() {
            let (at, member) = running.next(EngineError::Join).await;
            members.push((at, settled(member, &mut running).await?));
        }
        members.sort_by_key(|(at, _)| *at);
        Ok(members.into_iter().map(|(_, member)| member).collect())
    }

    /// Run one member of step `index`: its iterations one at a time, each
    /// action then its requirement instances, then `repeat.until`.
    ///
    /// An approval iteration without an accepted decision stops the member
    /// as that waiting occurrence, its earlier iterations already recorded.
    ///
    /// A restored iteration settlement is reused rather than run again. An
    /// action failure ends the member; `until` true stops it successfully,
    /// false continues with the output as `iteration.previous`, and an
    /// unevaluable `until` or an exhausted `max_iterations` fails it.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`], [`EngineError::DefinitionUnavailable`],
    /// [`EngineError::Checkpoint`], [`EngineError::Capture`], or
    /// [`EngineError::EvidenceUnavailable`] from its blocks.
    ///
    /// # Panics
    /// Panics when `index` does not name a step of `spec`, or when an empty
    /// path fails to select a settled output, which it cannot.
    async fn member(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Ledger,
        index: usize,
        item: Option<(u32, Option<CallInput>)>,
        deadline: Instant,
    ) -> Result<Result<Member, ApprovalOccurrence>, EngineError> {
        let step = &spec.steps[index];
        let item_index = item.as_ref().map(|(at, _)| *at);
        let iterations = step
            .repeat
            .as_ref()
            .map_or(1, |repeat| repeat.max_iterations);
        let (mut requirements, mut invocations) = (Vec::new(), Vec::new());
        let mut previous = Value::Null;
        let mut last = None;
        for iteration in 0..iterations {
            let instance = (item_index, step.repeat.as_ref().map(|_| iteration));
            let mut frame = Frame {
                item: item.clone(),
                iteration: step.repeat.as_ref().map(|_| Iteration {
                    index: iteration,
                    previous: previous.clone(),
                    output: None,
                }),
                own: None,
            };
            let mut own = if let Some(own) = self.restored_action(&step.id, instance) {
                own
            } else {
                let scope = Scope::new(evidence, ledger).framed(frame.clone());
                match bindings(&scope, &self.attached, step) {
                    Err(gap) => {
                        let mut own = unrun(step, gap, Speculation::None);
                        own.result.status = StepStatus::Failed;
                        own
                    }
                    Ok(bindings) => {
                        if let Action::Approval { message } = &step.action
                            && !self.decisions.contains_key(&(
                                step.id.clone(),
                                instance.0,
                                instance.1,
                            ))
                        {
                            return Ok(Err(ApprovalOccurrence {
                                step: step.id.clone(),
                                item: instance.0,
                                iteration: instance.1,
                                message: message.clone(),
                            }));
                        }
                        let mut tool_calls = self.resumed_tool_calls(&step.id, instance);
                        let attempted = self
                            .attempt(step, &bindings, deadline, instance, &mut tool_calls)
                            .await?;
                        let attempts = attempted.attempts;
                        let mut reached = bindings.sources();
                        if extracts_pull_request(step) {
                            reached.insert(pull_request_source());
                        }
                        let own = attempted.settle(step, reached, instance);
                        // Only a checkpointed run records the settlement, so only
                        // it copies the output into one.
                        if attempts > 0 && self.checkpoints.is_some() {
                            let producer = producer(&step.id, instance, attempts);
                            let reported = match reported(&own) {
                                Ok(record) => record,
                                Err(error) => {
                                    self.note_step(&producer, attempts - 1);
                                    self.forget(&producer, tool_calls.spent())?;
                                    return Err(error);
                                }
                            };
                            let settled = InvocationSettlement::Action {
                                result: Box::new(reported.value),
                                sources: sources(&own.state),
                            };
                            // An invocation whose interrupted attempts spent its
                            // retries settles without having dispatched.
                            if !tool_calls.has_room() {
                                let growth = |_: &_| Growth::Settlement(&producer, &settled);
                                self.keep(&mut tool_calls, growth).await?;
                            }
                            self.commit(
                                &producer,
                                Retained {
                                    value: settled,
                                    memory: reported.memory,
                                },
                            )?;
                        }
                        own
                    }
                }
            };
            invocations.extend(own.invocations.iter().cloned());
            frame.own = Some(own.clone());
            own.requirements = self
                .instance_requirements(spec, evidence, ledger, index, &frame, deadline)
                .await?;
            requirements.extend(own.requirements.iter().cloned());
            let output = match &own.state {
                Settled::Succeeded { output, sources } => CallInput {
                    value: CallValue::Json(
                        BoundJson::output(output, &[])
                            .expect("an empty path selects the whole output"),
                    ),
                    sources: sources.clone(),
                },
                Settled::NoOutput { .. } => {
                    last = Some(own);
                    break;
                }
            };
            let Some(repeat) = &step.repeat else {
                last = Some(own);
                break;
            };
            frame.own = Some(own.clone());
            if let Some(current) = &mut frame.iteration {
                current.output = Some(output.clone());
            }
            let scope = Scope::new(evidence, ledger).framed(frame);
            let stop = condition(&scope, &repeat.until, "until");
            let fail = |own: &mut StepDone, reason: String| {
                own.result.status = StepStatus::Failed;
                own.result.output = None;
                own.result.reason = Some(reason.clone());
                own.state = Settled::NoOutput {
                    status: StepStatus::Failed,
                    gap: Missing::failed(reason),
                };
                own.member = None;
            };
            match stop {
                Ok(true) => {
                    last = Some(own);
                    break;
                }
                Ok(false) if iteration + 1 == iterations => {
                    fail(
                        &mut own,
                        format!(
                            "until `{}` did not hold within max_iterations {iterations}",
                            repeat.until.path
                        ),
                    );
                    last = Some(own);
                }
                Ok(false) => previous = json(&output).into_owned(),
                Err(gap) => {
                    fail(&mut own, gap.reason);
                    last = Some(own);
                    break;
                }
            }
        }
        let last = last.unwrap_or_else(|| {
            unrun(
                step,
                Missing::failed("the step ran no iteration"),
                Speculation::None,
            )
        });
        Ok(Ok(Member {
            item: item_index,
            last,
            requirements,
            invocations,
        }))
    }

    /// Judge every requirement of step `index` for the invocation `frame`,
    /// concurrently, returning them in declaration order, each attributed to
    /// the frame's item and iteration.
    ///
    /// A capacity refusal waits for the other dispatched checks to settle
    /// before it returns, so their accepted settlements are kept.
    ///
    /// # Errors
    /// Returns the first orchestration failure a judgment returns.
    ///
    /// # Panics
    /// Panics when `index` does not name a step of `spec`.
    async fn instance_requirements(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Ledger,
        index: usize,
        frame: &Frame,
        deadline: Instant,
    ) -> Result<Vec<ExecutedRequirement>, EngineError> {
        let instance = frame.instance();
        let mut results = Vec::new();
        let mut running: Tasks<'_, usize, ExecutedRequirement, EngineError> = Tasks::default();
        for at in 0..spec.steps[index].requirements.len() {
            let scope = Scope::new(evidence, ledger).framed(frame.clone());
            match self.requirement(spec, &scope, (Some(index), at), instance, None, deadline) {
                Prepared::Settled(result) => results.push((at, result)),
                Prepared::Run(task) => running.push(at, task),
            }
        }
        while !running.is_empty() {
            let (at, result) = running.next(EngineError::Join).await;
            results.push((at, settled(result, &mut running).await?));
        }
        results.sort_by_key(|(at, _)| *at);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }
}
