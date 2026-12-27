//! Requirement checks and the judgments, reports and verdict they produce.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::time::Instant;
use wyrd_spec::card::verifier::{Check, Decide, Requirement, TraceCheck, VerifierSpec};
use wyrd_spec::vala::ids::TraceId;
use wyrd_spec::vala::trace::SpanRecord;
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, ExecutedRequirement, InputDeclaration, InvocationSettlement,
    Producer, RejectedCitation, RequirementDetail, RequirementDetails, RequirementOutcome,
    RequirementResult, ToolCallRecord,
};
use wyrd_spec::verification::{ContextCapture, TaskId, VerificationVerdict};

use super::attempts::{BUDGET_SPENT, BlockTimer, check_kind, reason};
use super::binding::{
    Attached, Bindings, Key, json, pull_request_extraction, requirement_at, requirement_bindings,
};
use super::progress::producer;
use super::scope::{Frame, Missing, Scope, StepDone};
use super::tasks::Prepared;
use super::{Instance, VerificationGraph};
use crate::assertion::{Compared, capture_actual, evaluate_item_mode, evaluate_single};
use crate::block::{BlockCall, CallInput, CallValue, CheckOutput, Position};
use crate::calls::ToolCallsOwner;
use crate::checkpoints::{Checkpoints, Growth};
use crate::citation::classify_citations;
use crate::drift::DriftChecks;
use crate::error::{BlockError, EngineError, ExecError};
use crate::jsonpath::extract_jsonpath_from;
use crate::trace::{TraceUnavailable, project_spans};

/// Requirement reason of an `each` assertion whose selector matched nothing.
const EMPTY_SELECTION: &str = "empty_selection";

/// Requirement reason when a check requiring citations has none accepted.
const UNCITED: &str = "invalid citation: the check requires a citation and no accepted citation supports the judgment";

/// The reason a check requiring citations is inconclusive when a citation
/// it supplied is still rejected once its corrections are spent.
const MISCITED: &str =
    "invalid citation: the check requires citations and one it supplied was rejected";

/// One run's read of each trace it names, shared by every check of that run.
pub(super) type TraceReads = Arc<
    std::sync::Mutex<
        HashMap<
            TraceId,
            Arc<tokio::sync::OnceCell<Result<Arc<Vec<SpanRecord>>, TraceUnavailable>>>,
        >,
    >,
>;

/// Where a check owned by `step`, or by the Verifier, sits.
const fn position(step: Option<&TaskId>) -> Position<'_> {
    match step {
        Some(step) => Position::StepCheck { step },
        None => Position::VerifierCheck,
    }
}

/// The judgment of every requirement of step `index` whose invocation
/// `done` produced no output: each takes the strongest of that gap and its
/// own binding gaps, without a call.
///
/// # Panics
/// Panics when `index` does not name a step of `spec`.
pub(super) fn missing_requirements(
    spec: &VerifierSpec,
    scope: &Scope<'_>,
    attached: &Attached,
    index: usize,
    done: &StepDone,
) -> Vec<ExecutedRequirement> {
    let frame = Frame {
        own: Some(done.clone()),
        ..Frame::default()
    };
    let scope = scope.framed(frame);
    (0..spec.steps[index].requirements.len())
        .map(|at| {
            let key = (Some(index), at);
            let gap = requirement_bindings(spec, &scope, attached, key)
                .err()
                .unwrap_or_else(|| Missing::failed("the step produced no output"));
            Judged::missing(gap).report(spec, key, (None, None))
        })
        .collect()
}

/// One requirement's judgment before capture and attribution.
struct Judged {
    /// The outcome.
    outcome: RequirementOutcome,
    /// Why it holds.
    reason: String,
    /// The compared actual value, already captured under the Verifier's
    /// context-capture mode.
    actual: Option<Value>,
    /// Citations of reachable original evidence.
    citations: Vec<Citation>,
    /// Supplied citations that were not accepted, each with why.
    rejected_citations: Vec<RejectedCitation>,
    /// Custom data an accepted Verdict carried.
    data: Option<Map<String, Value>>,
    /// Check-specific detail.
    detail: Option<RequirementDetail>,
    /// What executed the check.
    provenance: Option<CallProvenance>,
    /// Tools an Agent check called, in start order.
    tool_calls: Vec<ToolCallRecord>,
}

impl Judged {
    /// The reported result of the requirement at `key` for its owner's
    /// invocation `instance`.
    ///
    /// # Panics
    /// Panics when `key` does not name a requirement of `spec`.
    fn report(
        self,
        spec: &VerifierSpec,
        key: Key,
        (item_index, iteration_index): Instance,
    ) -> ExecutedRequirement {
        let requirement = requirement_at(spec, key);
        RequirementDetails {
            result: RequirementResult {
                id: requirement.id.clone(),
                step: key.0.map(|index| spec.steps[index].id.clone()),
                item_index,
                iteration_index,
                statement: requirement.statement.clone(),
                outcome: self.outcome,
                reason: self.reason,
                actual: self.actual,
                citations: self.citations,
                rejected_citations: self.rejected_citations,
                data: self.data,
                detail: self.detail,
            },
            check: requirement.check.clone(),
            provenance: self.provenance,
            tool_calls: self.tool_calls,
        }
    }

    /// The outcome of evidence that could not be supplied.
    fn missing(gap: Missing) -> Self {
        Self::bare(gap.cause.outcome(), gap.reason)
    }

    /// An inconclusive judgment, such as an isolated check failure.
    fn inconclusive(reason: String) -> Self {
        Self::bare(RequirementOutcome::Inconclusive, reason)
    }

    /// A judgment with only an outcome and reason.
    fn bare(outcome: RequirementOutcome, reason: String) -> Self {
        Self {
            outcome,
            reason,
            actual: None,
            citations: Vec::new(),
            rejected_citations: Vec::new(),
            data: None,
            detail: None,
            provenance: None,
            tool_calls: Vec::new(),
        }
    }

    /// A deterministic comparison: passed or failed, or inconclusive when the
    /// values cannot be compared. The borrowed actual value is captured
    /// under `capture`, so only `full` copies it.
    ///
    /// # Errors
    /// Returns the capture failure of an actual value that cannot be hashed.
    fn compared(
        compared: Result<Compared<'_>, ExecError>,
        capture: ContextCapture,
    ) -> Result<Self, ExecError> {
        match compared {
            Ok((passed, actual, message)) => {
                let outcome = if passed {
                    RequirementOutcome::Passed
                } else {
                    RequirementOutcome::Failed
                };
                Ok(Self {
                    actual: capture_actual(actual, capture)?,
                    ..Self::bare(
                        outcome,
                        message.unwrap_or_else(|| "the comparison held".to_owned()),
                    )
                })
            }
            Err(error) => Ok(Self::inconclusive(error.to_string())),
        }
    }

    /// An executor's judgment, unchanged except that its actual value is
    /// captured under `capture`.
    ///
    /// # Errors
    /// Returns the capture failure of an actual value that cannot be hashed.
    fn checked(output: CheckOutput, capture: ContextCapture) -> Result<Self, ExecError> {
        let outcome = match output.verdict.outcome {
            VerificationVerdict::Passed => RequirementOutcome::Passed,
            VerificationVerdict::Failed => RequirementOutcome::Failed,
            VerificationVerdict::Inconclusive => RequirementOutcome::Inconclusive,
        };
        Ok(Self {
            outcome,
            reason: output.verdict.reason,
            actual: capture_actual(output.actual.map(Cow::Owned), capture)?,
            citations: output.verdict.citations,
            rejected_citations: Vec::new(),
            data: output.verdict.data,
            detail: output.detail,
            provenance: output.provenance,
            tool_calls: Vec::new(),
        })
    }
}

/// Apply `rule` to the requirement outcomes.
///
/// Not-applicable outcomes leave the denominator; none applicable is
/// inconclusive. `all` fails on any failure, else is inconclusive on any
/// inconclusive. `pass_rate` passes when passed / applicable reaches the
/// threshold, counting inconclusive outcomes as applicable; below it, any
/// inconclusive outcome makes it inconclusive, otherwise it fails.
pub(super) fn decide(
    rule: Decide,
    outcomes: impl Iterator<Item = RequirementOutcome>,
) -> VerificationVerdict {
    let (mut passed, mut failed, mut inconclusive) = (0_u32, 0_u32, 0_u32);
    for outcome in outcomes {
        match outcome {
            RequirementOutcome::Passed => passed += 1,
            RequirementOutcome::Failed => failed += 1,
            RequirementOutcome::Inconclusive => inconclusive += 1,
            RequirementOutcome::NotApplicable => {}
        }
    }
    let applicable = passed + failed + inconclusive;
    if applicable == 0 {
        return VerificationVerdict::Inconclusive;
    }
    let reached = match rule {
        Decide::All => failed == 0 && inconclusive == 0,
        Decide::PassRate { threshold } => f64::from(passed) / f64::from(applicable) >= threshold,
    };
    match rule {
        Decide::All if failed > 0 => VerificationVerdict::Failed,
        _ if reached => VerificationVerdict::Passed,
        _ if inconclusive > 0 => VerificationVerdict::Inconclusive,
        _ => VerificationVerdict::Failed,
    }
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// Prepare one requirement at `key` for the owner's `instance`, with the
    /// `scored` judgment of a drift check. A step's requirement has none,
    /// since validation refuses steps beside drift checks.
    ///
    /// Its evidence gaps are the owning invocation's missing output, if any,
    /// and every explicit binding gap; the strongest cause wins, so a failed
    /// binding is never hidden behind an intentionally skipped owner. A
    /// requirement with a gap takes the gap's outcome without calling its
    /// check. Otherwise the prepared check first waits for room to record what
    /// it may produce, then for capacity, the run's bound then the engine's,
    /// and only once admitted spends an Agent invocation and records its
    /// attempt, so a check waiting for either spends nothing and one waiting
    /// for room holds no permit; an Agent check finding the run's budget spent
    /// is inconclusive without a call.
    ///
    /// The prepared check fails with [`EngineError::Busy`] when it is refused
    /// process capacity, [`EngineError::DefinitionUnavailable`] when its
    /// exact definition is unavailable, [`EngineError::Capture`] when its
    /// actual value cannot be hashed, and the checkpoint store's failure.
    ///
    /// # Panics
    /// Panics when `key` does not name a requirement of `spec`.
    pub(super) fn requirement(
        &self,
        spec: &Arc<VerifierSpec>,
        scope: &Scope<'_>,
        key: Key,
        instance: Instance,
        scored: Option<CheckOutput>,
        deadline: Instant,
    ) -> Prepared<'_, ExecutedRequirement, EngineError> {
        let requirement = requirement_at(spec, key);
        if let Some(InvocationSettlement::Requirement { result }) =
            self.restored(&requirement.id, instance)
        {
            return Prepared::Settled((**result).clone());
        }
        let inputs = match requirement_bindings(spec, scope, &self.attached, key) {
            Ok(inputs) => Bindings {
                pull_request: pull_request_extraction(spec, scope),
                scored,
                ..inputs
            },
            Err(gap) => {
                return Prepared::Settled(Judged::missing(gap).report(spec, key, instance));
            }
        };
        let engine = self;
        let spec = Arc::clone(spec);
        Prepared::Run(Box::pin(async move {
            let requirement = requirement_at(&spec, key);
            let attempt = engine.recorded(&requirement.id, instance) + 1;
            let producer = producer(&requirement.id, instance, attempt);
            let step = key.0.map(|index| &spec.steps[index].id);
            let mut tool_calls = engine.resumed_tool_calls(&requirement.id, instance);
            let native = !matches!(requirement.check, Check::Agent(_) | Check::Code(_));
            engine
                .keep(&mut tool_calls, |tool_calls| {
                    if native {
                        return Growth::Attempt(&producer);
                    }
                    Growth::Effect {
                        producer: &producer,
                        settlement: InvocationSettlement::Requirement {
                            result: Box::new(
                                Judged::inconclusive(String::new()).report(&spec, key, instance),
                            ),
                        },
                        bound: engine.checks.bound(&BlockCall {
                            id: &requirement.id,
                            position: position(step),
                            block: &requirement.check,
                            inputs: inputs.inputs.clone(),
                            workspace: inputs.workspace.clone(),
                            deadline,
                            attempt,
                            item_index: instance.0,
                            iteration_index: instance.1,
                            tool_calls: tool_calls.handle(),
                        }),
                    }
                })
                .await?;
            let permits = engine.admit().await;
            if matches!(requirement.check, Check::Agent(_)) && !engine.spend() {
                return Ok(
                    Judged::inconclusive(BUDGET_SPENT.to_owned()).report(&spec, key, instance)
                );
            }
            engine.begin(&producer)?;
            if native {
                tool_calls.release();
            }
            let capture = spec.context_capture.unwrap_or(ContextCapture::Full);
            let judged = engine
                .judge(
                    requirement,
                    step,
                    inputs,
                    capture,
                    deadline,
                    (&producer, &tool_calls),
                )
                .await?;
            let result = judged.report(&spec, key, instance);
            drop(permits);
            // Only a checkpointed run records the settlement, so only it
            // copies the judged actual value into one.
            if engine.checkpoints.is_some() {
                let settled = InvocationSettlement::Requirement {
                    result: Box::new(result.clone()),
                };
                // What the engine judged itself is known exactly, and only now.
                if native {
                    let growth = |_: &_| Growth::Settlement(&producer, &settled);
                    engine.keep(&mut tool_calls, growth).await?;
                }
                engine.commit(&producer, settled.into())?;
            }
            Ok(result)
        }))
    }

    /// Run the attempt `producer` of one requirement's check over its
    /// resolved bindings.
    ///
    /// A failed Agent or code check is inconclusive, and so is an `each`
    /// assertion selecting no value, with reason [`EMPTY_SELECTION`], so an
    /// empty selection never passes vacuously.
    ///
    /// The caller holds the check's permits. The check is timed into
    /// [`BLOCK_DURATION_SECONDS`] inside a debug `verification.block` span; a
    /// check that could
    /// not judge (an uncomparable value, an unreadable trace, a failed or
    /// refused executor) records `outcome="error"`. Host work an Agent or
    /// code check started settles before its outcome is classified or its
    /// records read. An Agent or code check resumes its invocation's
    /// `tool_calls` allowance, and a refused attempt is forgotten with what it spent.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`] when an Agent or code check is refused
    /// process capacity and [`EngineError::DefinitionUnavailable`] when its
    /// exact definition is unavailable, neither of which is judged and both
    /// of which forget `producer`'s attempt first, an error forgetting it,
    /// [`EngineError::EvidenceUnavailable`] when a deferring engine's trace
    /// has not landed yet, and [`EngineError::Capture`] when the actual value
    /// cannot be captured under `capture`.
    #[tracing::instrument(
        name = "verification.block",
        level = "debug",
        skip_all,
        fields(block = "check", kind = check_kind(&requirement.check), id = requirement.id.as_str())
    )]
    async fn judge(
        &self,
        requirement: &Requirement,
        step: Option<&TaskId>,
        bindings: Bindings,
        capture: ContextCapture,
        deadline: Instant,
        (producer, tool_calls): (&Producer, &ToolCallsOwner<C::Room>),
    ) -> Result<Judged, EngineError> {
        let sources = bindings.sources();
        let Bindings {
            inputs,
            workspace,
            pull_request,
            scored,
        } = bindings;
        let timer = BlockTimer::start(&self.clock, "check", check_kind(&requirement.check));
        let (judged, ok) = match &requirement.check {
            Check::Assert {
                each,
                operator,
                expected,
                ..
            } => {
                let observed = inputs.get("value").map_or(Cow::Owned(Value::Null), json);
                let compared = match (each, &*observed) {
                    (Some(_), Value::Array(items)) if items.is_empty() => {
                        timer.finish(true);
                        return Ok(Judged::inconclusive(EMPTY_SELECTION.to_owned()));
                    }
                    (Some(_), _) => {
                        evaluate_item_mode(&requirement.id, operator, expected, &observed)
                    }
                    (None, _) => evaluate_single(&requirement.id, operator, expected, &observed),
                };
                let ok = compared.is_ok();
                (Judged::compared(compared, capture), ok)
            }
            Check::Trace(trace) => {
                match self
                    .trace(&requirement.id, trace, &inputs, capture, deadline)
                    .await
                {
                    Ok((judged, ok)) => (Ok(judged), ok),
                    Err(error) => {
                        timer.finish(false);
                        return Err(error);
                    }
                }
            }
            Check::Agent(_) | Check::Code(_) => {
                self.record_spend(tool_calls, producer);
                let call = BlockCall {
                    id: &requirement.id,
                    position: position(step),
                    block: &requirement.check,
                    inputs,
                    workspace,
                    deadline,
                    attempt: producer.attempt,
                    item_index: producer.item_index,
                    iteration_index: producer.iteration_index,
                    tool_calls: tool_calls.handle(),
                };
                let required =
                    matches!(&requirement.check, Check::Agent(agent) if agent.citations_required);
                let result = match self.checks.execute(call).await {
                    Ok(mut output) => {
                        let supplied = std::mem::take(&mut output.verdict.citations);
                        let mut reachable = sources.clone();
                        reachable.extend(output.consumed.iter().cloned());
                        classify_citations(
                            self.evidence.as_deref(),
                            supplied,
                            &reachable,
                            pull_request.as_ref().map(|held| &held.value),
                        )
                        .await
                        .map(|(accepted, rejected)| {
                            output.verdict.citations = accepted;
                            (output, rejected)
                        })
                    }
                    Err(error) => Err(error),
                };
                tool_calls.settle().await;
                self.consumed(Some(producer))?;
                let (judged, ok) = match result {
                    Ok((output, rejected))
                        if required
                            && (output.verdict.citations.is_empty() || !rejected.is_empty()) =>
                    {
                        let reason = if output.verdict.citations.is_empty() {
                            UNCITED
                        } else {
                            MISCITED
                        };
                        (
                            Ok(Judged {
                                rejected_citations: rejected,
                                ..Judged::inconclusive(reason.to_owned())
                            }),
                            false,
                        )
                    }
                    Ok((output, rejected)) => (
                        Judged::checked(output, capture).map(|judged| Judged {
                            rejected_citations: rejected,
                            ..judged
                        }),
                        true,
                    ),
                    Err(BlockError::Busy { reason }) => {
                        timer.finish(false);
                        self.forget(producer, tool_calls.spent())?;
                        return Err(EngineError::Busy(reason));
                    }
                    Err(BlockError::Unavailable { reason }) => {
                        timer.finish(false);
                        self.forget(producer, tool_calls.spent())?;
                        return Err(EngineError::DefinitionUnavailable(reason));
                    }
                    Err(error) => (Ok(Judged::inconclusive(reason(&error))), false),
                };
                (
                    judged.map(|judged| Judged {
                        tool_calls: tool_calls.settled(),
                        ..judged
                    }),
                    ok,
                )
            }
            Check::Drift(drift) => (
                Judged::checked(
                    scored.unwrap_or_else(|| DriftChecks::default().judge(&requirement.id, drift)),
                    capture,
                ),
                true,
            ),
        };
        timer.finish(ok);
        Ok(judged?)
    }

    /// Compare the selected span value of the declared trace.
    ///
    /// The trace is read once per run, through [`Self::read`]. A trace that
    /// is not supplied or cannot be read is inconclusive; a selector matching
    /// nothing compares `null`. Returns the judgment and whether the check
    /// judged (`false` when it could not read or compare).
    ///
    /// # Errors
    /// Returns [`EngineError::EvidenceUnavailable`] when a deferring engine's
    /// trace has not landed yet.
    async fn trace(
        &self,
        id: &TaskId,
        trace: &TraceCheck,
        inputs: &BTreeMap<String, CallInput>,
        capture: ContextCapture,
        deadline: Instant,
    ) -> Result<(Judged, bool), EngineError> {
        let Some(CallValue::Evidence(InputDeclaration::Trace { trace_id })) =
            inputs.get("on").map(|input| &input.value)
        else {
            return Ok((
                Judged::inconclusive(format!("`{}` supplied no trace", trace.on)),
                false,
            ));
        };
        let spans = match self.read(*trace_id, deadline).await {
            Ok(spans) => spans,
            Err(error @ TraceUnavailable::NotYetLanded { .. }) if self.defer_unlanded => {
                return Err(EngineError::EvidenceUnavailable(error.to_string()));
            }
            Err(error) => {
                tracing::debug!(requirement = id.as_str(), %error, "trace evidence unreadable");
                return Ok((Judged::inconclusive(error.to_string()), false));
            }
        };
        let document = project_spans(*trace_id, &spans);
        let observed = match extract_jsonpath_from(&document, &trace.span_selector) {
            Ok(observed) => observed,
            Err(error) => return Ok((Judged::compared(Err(error), capture)?, false)),
        };
        let compared = evaluate_single(id, &trace.operator, &trace.expected, &observed);
        let ok = compared.is_ok();
        Ok((Judged::compared(compared, capture)?, ok))
    }

    /// The run's one read of `trace_id`: the first check naming it fetches
    /// within `deadline` and every other check of the run, concurrent or
    /// later, shares that result, failure included.
    ///
    /// # Errors
    /// Returns the shared fetch's [`TraceUnavailable`].
    async fn read(
        &self,
        trace_id: TraceId,
        deadline: Instant,
    ) -> Result<Arc<Vec<SpanRecord>>, TraceUnavailable> {
        let cell = Arc::clone(
            self.reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(trace_id)
                .or_default(),
        );
        cell.get_or_init(|| async {
            let wait = deadline.saturating_duration_since(Instant::now());
            self.traces.fetch(trace_id, wait).await
        })
        .await
        .clone()
    }
}
