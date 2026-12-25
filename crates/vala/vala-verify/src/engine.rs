//! The process-wide verification engine and the contracts its host supplies.
//!
//! One [`VerificationEngine`] serves every direct request of a process. It
//! owns the order of admission, execution and recording, so the recording
//! reservation it takes before any work is transferred or released exactly
//! once on every exit. The host owns what those stages act on: it resolves
//! and authorizes targets, supplies capacity and scoped executors through
//! [`ExecutionResources`], and reserves and stores records through
//! [`VerificationRecording`]. Both are statically dispatched over the host's
//! per-request context `C`, so one handle serves requests that borrow
//! different callers without holding any of them.
//!
//! Host calls are generic; the decisions between them (deadlines, failure
//! classification, evidence ownership) are not.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::time::{Instant, timeout_at};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, VerificationRequest, VerificationResult,
};

use crate::blocks::{EngineError, VerificationGraph};

/// The exact Verifier and subject one direct execution resolved, borrowed
/// from the host's target.
#[derive(Debug, Clone, Copy)]
pub struct DirectTarget<'a> {
    /// Exact Verifier reference.
    pub verifier: &'a CardRef,
    /// The Verifier's building-block spec.
    pub spec: &'a Arc<VerifierSpec>,
    /// Exact subject reference.
    pub subject: &'a CardRef,
}

/// Authorized targets, capacity and scoped executors of one host.
///
/// [`VerificationEngine::execute`] calls each method at most once per
/// request, in declaration order after [`Self::direct_timeout`]. `C` is the
/// host's context of one request, such as its caller.
pub trait ExecutionResources<C: Sync>: Send + Sync {
    /// The host's resolved target, held for the whole execution.
    type Target: Send + Sync;

    /// Direct capacity, released when dropped.
    type Permit: Send;

    /// The longest a direct execution may take from its arrival.
    fn direct_timeout(&self) -> Duration;

    /// Resolve the exact Verifier and subject `request` names, once eligible
    /// for direct execution. The engine bounds the wait by the arrival
    /// deadline.
    ///
    /// # Errors
    /// Returns the refusal of a target that is unknown to the caller or
    /// cannot run directly, or the failure of its lookup.
    fn resolve(
        &self,
        call: &C,
        request: &VerificationRequest,
    ) -> impl Future<Output = Result<Self::Target, WyrdError>> + Send;

    /// The engine's view of `target`.
    fn target(target: &Self::Target) -> DirectTarget<'_>;

    /// Decide whether the caller may run `target` as `execution_id`,
    /// recording the decision without waiting for it. `None` means the
    /// target did not resolve, so the caller learns why only when it may run
    /// some Verifier.
    ///
    /// # Errors
    /// Returns the permission denial.
    fn authorize(
        &self,
        call: &C,
        request: &VerificationRequest,
        execution_id: ExecutionId,
        target: Option<&Self::Target>,
    ) -> Result<(), WyrdError>;

    /// Admit the execution's records to the tenant's ingress budget. The
    /// engine bounds the wait by the arrival deadline.
    ///
    /// # Errors
    /// Returns the budget refusal, or the failure of its lookup.
    fn admit_ingress(&self, call: &C) -> impl Future<Output = Result<(), WyrdError>> + Send;

    /// Take direct execution capacity without waiting.
    ///
    /// # Errors
    /// Returns the retryable refusal when none is free.
    fn admit_capacity(&self, call: &C) -> Result<Self::Permit, WyrdError>;

    /// Build the graph of one execution, its executors scoped to the
    /// accepted caller.
    ///
    /// # Errors
    /// Returns the failure that keeps an accepted execution from starting.
    fn bind(
        &self,
        call: &C,
        request: &VerificationRequest,
        target: &Self::Target,
    ) -> Result<VerificationGraph, WyrdError>;

    /// Drive `future`, the execution's graph run, inside the host's
    /// accounting for the execution.
    ///
    /// The output is opaque to the host, so it can only return what the
    /// engine's own run produced, never a judgment of its making.
    fn scope<F, T>(&self, call: &C, future: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send;
}

/// What one completed direct execution records.
#[derive(Debug, Clone, Copy)]
pub struct DirectRecord<'a> {
    /// The execution's identity, which correlates every record of it.
    pub execution_id: ExecutionId,
    /// The request with exactly the inputs the caller declared.
    pub request: &'a VerificationRequest,
    /// The exact Verifier and subject judged.
    pub target: DirectTarget<'a>,
    /// The ordered detail, carrying the evidence the engine added.
    pub outcome: &'a ExecutedOutcome,
    /// When the accepted execution started.
    pub started_at: DateTime<Utc>,
}

/// Bounded, asynchronous recording of one host.
///
/// Neither method waits: a record is delivered, retried and accounted for by
/// the host after the caller has its answer.
pub trait VerificationRecording<C>: Send + Sync {
    /// Capacity for one execution's input and result, released when dropped
    /// unused.
    type Reservation: Send;

    /// Reserve capacity for the input and the result together, or neither.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the host cannot
    /// hold both.
    fn reserve(&self, call: &C) -> Result<Self::Reservation, WyrdError>;

    /// Record `record` on the capacity `reservation` holds. The verdict is
    /// already decided, so a failure is the host's to account for and never
    /// reaches the caller.
    fn record(&self, call: &C, reservation: Self::Reservation, record: DirectRecord<'_>);
}

/// Why a direct execution returned no result, by the outcome its host
/// reports.
#[derive(Debug, Error)]
pub enum DirectError {
    /// The request was refused as made.
    #[error(transparent)]
    Refused(WyrdError),
    /// The host cannot run the request now.
    #[error(transparent)]
    Unavailable(WyrdError),
    /// The arrival deadline, or the Verifier's shorter limit, passed.
    #[error(transparent)]
    TimedOut(WyrdError),
    /// The accepted execution failed without a verdict.
    #[error(transparent)]
    Errored(WyrdError),
}

impl DirectError {
    /// The outcome label of this failure.
    #[must_use]
    pub const fn outcome(&self) -> &'static str {
        match self {
            Self::Refused(_) => "refused",
            Self::Unavailable(_) => "unavailable",
            Self::TimedOut(_) => "timed_out",
            Self::Errored(_) => "errored",
        }
    }

    /// The expiry of a deadline `timeout` after arrival.
    fn timed_out(timeout: Duration) -> Self {
        Self::TimedOut(WyrdError::VerificationExecutionTimedOut {
            message: "the Verifier exceeded the direct execution deadline".to_owned(),
            details: serde_json::json!({ "deadline_seconds": timeout.as_secs() }),
        })
    }

    /// Classify the graph failure `error` of an execution whose deadline has
    /// passed when `expired`, reporting the host's `timeout`.
    ///
    /// A capacity wait the deadline ended is the deadline's expiry, not a
    /// refusal the caller should retry.
    fn from_graph(error: EngineError, expired: bool, timeout: Duration) -> Self {
        let unavailable = |message: &str, reason: String| {
            Self::Unavailable(WyrdError::ServiceUnavailable {
                message: message.to_owned(),
                details: serde_json::json!({ "reason": reason }),
            })
        };
        match error {
            EngineError::DeadlineExceeded => Self::timed_out(timeout),
            EngineError::Busy(_) if expired => Self::timed_out(timeout),
            EngineError::Plan(error) => Self::Errored(error),
            EngineError::Busy(reason) => unavailable(
                "the verification runtime has no capacity for this Verifier now",
                reason,
            ),
            EngineError::InputInvalid(reason) => {
                Self::Refused(WyrdError::VerificationInputInvalid {
                    details: serde_json::json!({ "reason": reason }),
                    message: reason,
                })
            }
            EngineError::InputTooLarge(reason) => {
                Self::Refused(WyrdError::VerificationInputTooLarge {
                    details: serde_json::json!({ "reason": reason }),
                    message: reason,
                })
            }
            EngineError::DefinitionUnavailable(reason) => {
                Self::Errored(WyrdError::registry_card_not_found(reason))
            }
            EngineError::EvidenceUnavailable(reason) => {
                unavailable("the verification evidence cannot be admitted now", reason)
            }
            error => Self::Errored(WyrdError::internal(error.to_string())),
        }
    }
}

impl From<DirectError> for WyrdError {
    /// The public error, without the outcome it was reported under.
    fn from(error: DirectError) -> Self {
        match error {
            DirectError::Refused(error)
            | DirectError::Unavailable(error)
            | DirectError::TimedOut(error)
            | DirectError::Errored(error) => error,
        }
    }
}

/// The one verification engine of a process, over the host's `resources` and
/// `recording`.
///
/// It holds no request state: each execution's caller arrives with the call
/// and its graph is built, run and dropped inside it.
#[derive(Debug)]
pub struct VerificationEngine<R, W> {
    /// Targets, capacity and scoped executors.
    resources: R,
    /// Bounded recording of inputs and results.
    recording: W,
}

impl<R, W> VerificationEngine<R, W> {
    /// The engine over `resources` and `recording`.
    #[must_use]
    pub const fn new(resources: R, recording: W) -> Self {
        Self {
            resources,
            recording,
        }
    }

    /// The host resources every execution runs on.
    #[must_use]
    pub const fn resources(&self) -> &R {
        &self.resources
    }

    /// Execute one exact Verifier over the evidence of `request` and return
    /// its compact result.
    ///
    /// Everything from the target lookup to the verdict ends by
    /// [`ExecutionResources::direct_timeout`] after `arrived`, which the
    /// Verifier's own `limits.timeout_seconds` can only shorten. The target
    /// resolves and is authorized first; the input and result are then
    /// reserved together before any budget, capacity or work is taken, so a
    /// refusal leaves nothing behind. The result is recorded without waiting
    /// for its delivery. The execution ID is recorded on the current span's
    /// `execution_id` field.
    ///
    /// # Errors
    /// Returns [`DirectError::Refused`] for a target, permission, staging,
    /// ingress or input refusal, [`DirectError::Unavailable`] without
    /// capacity or readable evidence, [`DirectError::TimedOut`] past the
    /// deadline, and [`DirectError::Errored`] when the accepted execution
    /// cannot start or fails without a verdict.
    ///
    /// # Cancellation
    /// Dropping the future drops the running graph and releases the
    /// reservation and capacity; nothing is recorded.
    pub async fn execute<C: Sync>(
        &self,
        call: &C,
        mut request: VerificationRequest,
        arrived: Instant,
    ) -> Result<VerificationResult, DirectError>
    where
        R: ExecutionResources<C>,
        W: VerificationRecording<C>,
    {
        let timeout = self.resources.direct_timeout();
        let deadline = arrived + timeout;
        let execution_id = ExecutionId::new_v7();
        tracing::Span::current().record("execution_id", tracing::field::display(execution_id));

        let resolved = timeout_at(deadline, self.resources.resolve(call, &request))
            .await
            .map_err(|_| DirectError::timed_out(timeout))?;
        self.resources
            .authorize(call, &request, execution_id, resolved.as_ref().ok())
            .map_err(DirectError::Refused)?;
        let resolved = resolved.map_err(DirectError::Refused)?;
        let reservation = self.recording.reserve(call).map_err(DirectError::Refused)?;
        timeout_at(deadline, self.resources.admit_ingress(call))
            .await
            .map_err(|_| DirectError::timed_out(timeout))?
            .map_err(DirectError::Refused)?;
        let _permit = self
            .resources
            .admit_capacity(call)
            .map_err(DirectError::Unavailable)?;

        let target = R::target(&resolved);
        let started_at = Utc::now();
        let deadline = tightened(target.spec, arrived, deadline);
        let graph = self
            .resources
            .bind(call, &request, &resolved)
            .map_err(DirectError::Errored)?;
        let inputs = std::mem::take(&mut request.inputs);
        let run = graph.run(Arc::clone(target.spec), inputs, deadline);
        // The step buffers stay admitted until the compact reply is built.
        let mut judged =
            self.resources.scope(call, run).await.map_err(|error| {
                DirectError::from_graph(error, Instant::now() >= deadline, timeout)
            })?;
        restore_inputs(target.spec, &mut request, &mut judged.value);
        self.recording.record(
            call,
            reservation,
            DirectRecord {
                execution_id,
                request: &request,
                target,
                outcome: &judged.value,
                started_at,
            },
        );
        Ok(VerificationResult {
            execution_id,
            run_id: request.run_id,
            verifier: target.verifier.clone(),
            subject: target.subject.clone(),
            outcome: judged.value.compact(),
            deployment_environment: request.deployment_environment,
        })
    }
}

/// `deadline`, or the Verifier's own `limits.timeout_seconds` after
/// `arrived` when that is sooner.
fn tightened(spec: &VerifierSpec, arrived: Instant, deadline: Instant) -> Instant {
    spec.limits
        .as_ref()
        .and_then(|limits| limits.timeout_seconds)
        .map_or(deadline, |seconds| {
            deadline.min(arrived + Duration::from_secs(u64::from(seconds)))
        })
}

/// Return the caller's declarations from `outcome` to `request`, leaving the
/// outcome only the evidence the engine added.
///
/// The graph hands back the one evidence copy it ran on, so nothing is
/// cloned. Added slots are exactly those the Verifier does not declare.
fn restore_inputs(
    spec: &VerifierSpec,
    request: &mut VerificationRequest,
    outcome: &mut ExecutedOutcome,
) {
    let (declared, added): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut outcome.evidence)
        .into_iter()
        .partition(|(slot, _)| spec.inputs.contains_key(slot));
    (request.inputs, outcome.evidence) = (declared, added);
}

#[cfg(test)]
mod tests;
