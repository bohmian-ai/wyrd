//! The process-wide verification engine and the contracts its host supplies.
//!
//! One [`VerificationEngine`] serves every direct request and every queued
//! execution of a process. It owns the order of admission, execution and
//! recording, so each reservation it takes before any work is transferred or
//! released exactly once on every exit. The host owns what those stages act
//! on: it resolves and authorizes targets, supplies capacity and scoped
//! executors through [`ExecutionResources`], reserves and stores records
//! through [`VerificationRecording`], and admits, claims, renews and settles
//! queued work through [`VerificationQueue`]. All are statically dispatched, direct calls over the
//! host's per-request context, so one handle serves requests that borrow
//! different callers without holding any of them.
//!
//! Queued work has one way in, [`VerificationEngine::submit`]: its input is
//! staged carrying the only call that can admit it, which the host makes once
//! that input is durable. Work therefore never becomes runnable ahead of its
//! own input, whichever producer queued it. It has one way out,
//! [`VerificationEngine::run_worker`], which the host supervises: the queue
//! claims each execution and drives it through [`Claim::run`](crate::Claim::run).
//!
//! Host calls are generic; the decisions between them (deadlines, failure
//! classification, evidence ownership) are not.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use vala_verify_eval::{EngineError, VerificationGraph};
use vala_verify_history::{Admission, Candidate, HistoryKey};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, VerificationRequest, VerificationResult,
};
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use crate::account::possible;
use crate::claim::Requeue;
use crate::progress::{HistoryQueue, HistoryRecording};
use crate::state::CheckpointRecord;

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

    /// Decide whether the caller's workspace may start new work at all. The
    /// engine asks before it resolves anything, so a workspace refused all
    /// new work learns nothing about which Cards exist, and bounds the wait
    /// by the arrival deadline.
    ///
    /// # Errors
    /// Returns the workspace's refusal, or the failure of its lookup.
    fn admit_tenant(&self, call: &C) -> impl Future<Output = Result<(), WyrdError>> + Send;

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
/// Recording an execution's input and result never waits: the host delivers,
/// retries and accounts for each after the call returns. Only a claim waits:
/// [`Self::reserve_checkpoint`] and [`Self::record_checkpoint`] in the
/// background flush of its [`RunState`](crate::RunState), never while a step
/// runs, and [`Self::record_result`] once its execution has ended.
pub trait VerificationRecording: Send + Sync {
    /// The host's context of one direct request, such as its caller.
    type Call<'a>: Sync;

    /// Capacity for one direct execution's input and result, released when
    /// dropped unused.
    type Reservation: Send;

    /// One queued execution's input record.
    type Input: Send;

    /// Capacity for one queued execution's input, released when dropped
    /// unused.
    type InputReservation: Send;

    /// Capacity for one revision of an execution's state, released when
    /// dropped unused.
    type CheckpointReservation: Send;

    /// One claimed execution's built result.
    type Result: Send;

    /// Reserve capacity for the input and the result together, or neither.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the host cannot
    /// hold both.
    fn reserve(&self, call: &Self::Call<'_>) -> Result<Self::Reservation, WyrdError>;

    /// Record `record` on the capacity `reservation` holds. The verdict is
    /// already decided, so a failure is the host's to account for and never
    /// reaches the caller.
    fn record(
        &self,
        call: &Self::Call<'_>,
        reservation: Self::Reservation,
        record: DirectRecord<'_>,
    );

    /// Reserve capacity for one queued execution's input.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the host cannot
    /// hold it.
    fn reserve_input(&self) -> Result<Self::InputReservation, WyrdError>;

    /// Stage `tenant`'s `input` on the capacity `reservation` holds.
    ///
    /// The host calls `acknowledged` with the input's tenant once this input
    /// is durable, and drops it uncalled when the input is lost.
    fn stage_input(
        &self,
        reservation: Self::InputReservation,
        tenant: DataTenantId,
        input: Self::Input,
        acknowledged: impl FnOnce(DataTenantId) + Send + 'static,
    );

    /// Reserve capacity for one revision, waiting while there is none, so a
    /// revision is never shed. Dropping the future stops waiting.
    fn reserve_checkpoint(&self) -> impl Future<Output = Self::CheckpointReservation> + Send;

    /// Write `record` on the capacity `reservation` holds and return whether
    /// it is now the accepted content of its revision.
    ///
    /// The host retries a physical write itself. It returns `false` when the
    /// revision already holds other content, cannot be encoded, or its
    /// acceptance is unknown; the claim then writes nothing more. Dropping
    /// the future abandons a revision not staged yet, though work the host
    /// cannot stop may hold `record` until it ends.
    fn record_checkpoint(
        &self,
        reservation: Self::CheckpointReservation,
        record: CheckpointRecord,
    ) -> impl Future<Output = bool> + Send;

    /// Record `tenant`'s claimed `result`, waiting for capacity so it is
    /// never shed, and return whether every row of it is durable.
    ///
    /// The host resends the identical rows itself. It returns `false` when
    /// the result was refused or its acknowledgement was lost; a later claim
    /// then delivers the same selected result again. Dropping the future
    /// while it waits for capacity records nothing.
    fn record_result(
        &self,
        tenant: DataTenantId,
        result: Self::Result,
    ) -> impl Future<Output = bool> + Send;
}

/// The one transition a claim ends its execution's lease with.
#[derive(Debug, Clone, PartialEq)]
pub enum ClaimSettlement<C> {
    /// Its selected result is durable: complete the execution with it.
    Complete(C),
    /// End it `cancelled`, `timed_out` or `errored`, without a verdict.
    Terminate(VerificationExecutionStatus, VerificationError),
    /// Nothing terminal was decided: queue it again.
    Requeue(Requeue),
    /// The process stops before deciding: queue it again at once without
    /// spending an attempt.
    Release,
}

/// What settling a claim committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// The execution completed with its result.
    Completed,
    /// The execution ended in this status without a verdict.
    Terminated(VerificationExecutionStatus),
    /// Another attempt is scheduled.
    Retrying,
    /// The retry found no attempt left, so the execution errored.
    Exhausted,
    /// The execution is queued again without spending an attempt.
    Deferred,
    /// The execution is queued to recheck what it waits for.
    Parked,
    /// The execution is queued again as if never claimed.
    Released,
    /// The claim no longer holds the lease, so nothing changed.
    Stale,
}

impl Settled {
    /// The stable outcome label of this settlement.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Terminated(status) => status.into(),
            Self::Retrying => "retrying",
            Self::Exhausted => "exhausted",
            Self::Deferred => "deferred",
            Self::Parked => "parked",
            Self::Released => "released",
            Self::Stale => "stale_lease",
        }
    }
}

/// Bounded admission of queued work whose input is durable, the claims and
/// leases of the worker that runs it, and the fenced settlement of each claim.
pub trait VerificationQueue: Send + Sync {
    /// Capacity for one execution, released when dropped unused.
    type Reservation: Send + 'static;

    /// What the host admits: the execution, its producer's claim and the
    /// caller awaiting it.
    type Admission: Send + 'static;

    /// One claimed execution and the lease token its settlement is fenced by,
    /// owned by that claim, which offers its settlements one at a time.
    type Lease: Send;

    /// One claim that committed too late to start, borrowed for its
    /// [release](Self::release).
    type Late<'a>: Send;

    /// What the host commits, beside the status, for a completed execution.
    type Completion: Send + Sync;

    /// Why a settlement did not commit.
    type Error: Display + Send;

    /// What the host's claims are taken and run with, shared by every claim
    /// of the worker [`VerificationEngine::run_worker`] runs.
    type Worker: Send + Sync + 'static;

    /// Reserve capacity for one execution without waiting.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when none is free.
    fn reserve(&self) -> Result<Self::Reservation, WyrdError>;

    /// Hand `tenant`'s `admission` to the queue on the capacity `reservation`
    /// holds, without waiting for it to commit. The engine calls this only
    /// from the acknowledgement of the execution's own input, or for a refused
    /// execution that records none.
    fn admit(reservation: Self::Reservation, tenant: DataTenantId, admission: Self::Admission);

    /// Commit `settlement` if `lease` still holds its execution, and report
    /// what was committed: [`Settled::Stale`], changing nothing, when another
    /// claim holds it or it already ended.
    ///
    /// # Errors
    /// Returns the host's failure when it could not commit. The claim offers
    /// the same settlement again while its lease holds.
    fn settle(
        lease: &mut Self::Lease,
        settlement: &ClaimSettlement<Self::Completion>,
    ) -> impl Future<Output = Result<Settled, Self::Error>> + Send;

    /// Claim due executions with `worker` until `stop` is cancelled, each
    /// under a fresh lease token, and drive each through
    /// [`Claim::run`](crate::Claim::run) to its settlement.
    ///
    /// The host bounds how many run at once and shares claims fairly between
    /// tenants. Once `stop` is cancelled it takes no new claim,
    /// [releases](Self::release) one that committed too late to start, gives
    /// running claims its drain grace, then abandons them. It returns only
    /// after every claim has ended. Dropping the future ends them unsettled
    /// and leaves their executions to lease expiry.
    fn run_claims(
        &self,
        worker: &Arc<Self::Worker>,
        stop: CancellationToken,
    ) -> impl Future<Output = ()> + Send;

    /// Keep the lease of every claim `worker` is running until `stop` is
    /// cancelled, and cancel the [`lost`](crate::Claim::lost) token of a
    /// claim whose lease is gone.
    fn run_renewals(
        &self,
        worker: &Self::Worker,
        stop: CancellationToken,
    ) -> impl Future<Output = ()> + Send;

    /// Give back `late`'s execution without spending an attempt, fenced as a
    /// [`ClaimSettlement::Release`] offered to [`Self::settle`] is.
    ///
    /// # Errors
    /// As [`Self::settle`]; the lease then expires into a reclaim.
    fn release(late: Self::Late<'_>) -> impl Future<Output = Result<Settled, Self::Error>> + Send;
}

/// Capacity to submit one queued execution, from
/// [`VerificationEngine::reserve_submission`].
///
/// [`VerificationEngine::submit`] consumes it; dropping it releases both
/// halves.
#[must_use = "dropping the reservation releases its capacity"]
pub struct SubmissionReservation<W: VerificationRecording, Q: VerificationQueue> {
    /// The queue slot the acknowledged execution is admitted on.
    queue: Q::Reservation,
    /// The recording slot its input is staged on.
    input: W::InputReservation,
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

/// The one verification engine of a process, over the host's `resources`,
/// `recording` and `queue`.
///
/// It holds no request state: each execution's caller arrives with the call
/// and its graph is built, run and dropped inside it.
#[derive(Debug)]
pub struct VerificationEngine<R, W, Q> {
    /// Targets, capacity and scoped executors.
    resources: R,
    /// Bounded recording of inputs and results.
    recording: W,
    /// Bounded admission of queued work, and the claims that run it.
    queue: Q,
}

impl<R, W: VerificationRecording, Q: VerificationQueue> VerificationEngine<R, W, Q> {
    /// The engine over `resources`, `recording` and `queue`.
    #[must_use]
    pub const fn new(resources: R, recording: W, queue: Q) -> Self {
        Self {
            resources,
            recording,
            queue,
        }
    }

    /// Reserve everything one queued execution needs before its producer
    /// claims or stages anything: a queue slot, then its input's slot.
    ///
    /// Producers that must not claim a source they cannot hand off reserve
    /// first; the capacity is held until [`Self::submit`] or its drop.
    ///
    /// # Errors
    /// Returns the queue's or the recording's refusal, holding neither slot.
    pub fn reserve_submission(&self) -> Result<SubmissionReservation<W, Q>, WyrdError> {
        let queue = self.queue.reserve()?;
        let input = self.recording.reserve_input()?;
        Ok(SubmissionReservation { queue, input })
    }

    /// Stage `tenant`'s `input` and admit `admission` once that input is
    /// durable.
    ///
    /// This returns when the input is staged; the execution is not queued
    /// yet. The admission and its queue slot travel with the input, so only
    /// that input's acknowledgement can admit them, at most once, and a lost
    /// input drops them: the slot is released and whoever awaits the
    /// admission sees it gone.
    pub fn submit(
        &self,
        reservation: SubmissionReservation<W, Q>,
        tenant: DataTenantId,
        input: W::Input,
        admission: Q::Admission,
    ) {
        let SubmissionReservation { queue, input: slot } = reservation;
        self.recording
            .stage_input(slot, tenant, input, move |tenant| {
                Q::admit(queue, tenant, admission);
            });
    }

    /// Hand the queue an execution of `tenant` the host refused before it
    /// recorded any input, so the queue only settles it. The input's slot is
    /// released unused.
    pub fn submit_refused(
        &self,
        reservation: SubmissionReservation<W, Q>,
        tenant: DataTenantId,
        admission: Q::Admission,
    ) {
        Q::admit(reservation.queue, tenant, admission);
    }

    /// Run queued executions with the host's `worker` until `stop` is
    /// cancelled and every claim it took has ended.
    ///
    /// Renewal outlives `stop`: claims still draining keep their leases, so
    /// no other worker takes an execution this one is about to settle.
    ///
    /// # Cancellation
    /// Dropping the future ends every running claim unsettled; another worker
    /// resumes each from its accepted state once its lease expires.
    ///
    /// # Panics
    /// Panics when the host's claim loop or renewal does, as outside the
    /// runtime it needs.
    pub async fn run_worker(&self, worker: &Arc<Q::Worker>, stop: CancellationToken) {
        let drained = CancellationToken::new();
        let claims = async {
            self.queue.run_claims(worker, stop).await;
            drained.cancel();
        };
        tokio::join!(claims, self.queue.run_renewals(worker, drained.clone()));
    }

    /// The host resources every execution runs on.
    #[must_use]
    pub const fn resources(&self) -> &R {
        &self.resources
    }

    /// Execute one exact Verifier over the evidence of `request` and return
    /// its compact result.
    ///
    /// Everything from the workspace's admission to the verdict ends by
    /// [`ExecutionResources::direct_timeout`] after `arrived`, which the
    /// Verifier's own `limits.timeout_seconds` can only shorten. The
    /// workspace is admitted before the target resolves and is authorized;
    /// the input and result are then
    /// reserved together before any budget, capacity or work is taken, so a
    /// refusal leaves nothing behind. The result is recorded without waiting
    /// for its delivery. The execution ID is recorded on the current span's
    /// `execution_id` field.
    ///
    /// # Errors
    /// Returns [`DirectError::Refused`] for a workspace, target, permission,
    /// staging, ingress or input refusal, [`DirectError::Unavailable`] without
    /// capacity or readable evidence, [`DirectError::TimedOut`] past the
    /// deadline, and [`DirectError::Errored`] when the accepted execution
    /// cannot start or fails without a verdict.
    ///
    /// # Cancellation
    /// Dropping the future drops the running graph and releases the
    /// reservation and capacity; nothing is recorded.
    pub async fn execute<'c>(
        &self,
        call: &W::Call<'c>,
        mut request: VerificationRequest,
        arrived: Instant,
    ) -> Result<VerificationResult, DirectError>
    where
        R: ExecutionResources<W::Call<'c>>,
    {
        let timeout = self.resources.direct_timeout();
        let deadline = arrived + timeout;
        let execution_id = ExecutionId::new_v7();
        tracing::Span::current().record("execution_id", tracing::field::display(execution_id));

        timeout_at(deadline, self.resources.admit_tenant(call))
            .await
            .map_err(|_| DirectError::timed_out(timeout))?
            .map_err(DirectError::Refused)?;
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
        let deadline = tightened(target.spec, arrived, Duration::ZERO, deadline);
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

impl<R, W: HistoryRecording, Q: HistoryQueue> VerificationEngine<R, W, Q> {
    /// Stage `input` for `spec` as revision zero of the execution `key`'s
    /// history, stored for `owner`, and activate `admission` with exactly that
    /// revision selected, once every frame of it is acknowledged.
    ///
    /// Like [`Self::submit`], this returns when the input is staged, only
    /// its own acknowledgements activate it, at most once, and a lost input
    /// releases everything it held.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputTooLarge`] when the input cannot
    /// be recorded, or leaves no room for what `spec` records at the least,
    /// and the host's refusal when it cannot stage every frame. Either way
    /// nothing is staged or held.
    pub fn submit_history(
        &self,
        reservation: SubmissionReservation<W, Q>,
        key: HistoryKey,
        owner: &W::Owner,
        spec: &VerifierSpec,
        input: &Admission,
        admission: Q::Admission,
    ) -> Result<(), WyrdError> {
        let SubmissionReservation { queue, input: slot } = reservation;
        let too_large = |reason: String| WyrdError::VerificationInputTooLarge {
            message: "the verification input cannot be recorded".to_owned(),
            details: serde_json::json!({ "reason": reason }),
        };
        let candidate = Candidate::input(key, input, self.recording.ledger())
            .map_err(|error| too_large(error.to_string()))?;
        if !possible(spec, input, candidate.chain().extent()) {
            return Err(too_large(
                "the Verifier over this input exceeds what one execution can record".to_owned(),
            ));
        }
        let selected = candidate.pointer();
        let mut unacknowledged: BTreeSet<_> = candidate.frames().map(|frame| frame.id()).collect();
        let mut activation = Some((queue, admission));
        self.recording
            .stage_history(slot, owner, candidate, move |frame| {
                unacknowledged.remove(&frame);
                if unacknowledged.is_empty()
                    && let Some((queue, admission)) = activation.take()
                {
                    Q::activate(queue, key, selected, admission);
                }
            })
    }
}

/// `deadline`, or the Verifier's own `limits.timeout_seconds` after
/// `arrived` when that is sooner, less what was already `spent` of it.
pub(crate) fn tightened(
    spec: &VerifierSpec,
    arrived: Instant,
    spent: Duration,
    deadline: Instant,
) -> Instant {
    spec.limits
        .as_ref()
        .and_then(|limits| limits.timeout_seconds)
        .map_or(deadline, |seconds| {
            let limit = Duration::from_secs(u64::from(seconds));
            deadline.min(arrived + limit.saturating_sub(spent))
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
pub(crate) mod tests;
