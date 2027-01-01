//! The in-memory host of the benchmarked engine: one resolved empty Verifier,
//! bounded execution capacity, and bounded recording that counts what it
//! stored.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use vala_verify::{
    ClaimSettlement, DirectRecord, DirectTarget, ExecutionResources, Settled, VerificationQueue,
    VerificationRecording,
};
use vala_verify_eval::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CheckExecutor, CheckOutput,
    InMemoryTraceSource, VerificationGraph,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::{Action, Check, VerifierSpec};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::VerificationRequest;

/// Direct executions the host runs at once, as many as a production server
/// does.
pub(crate) const CAPACITY: usize = 256;

/// Records one execution reserves: its input and its result.
const RECORDS: u32 = 2;

/// Records the host holds at once: room for every execution it admits.
const RECORD_SLOTS: usize = CAPACITY * RECORDS as usize;

/// Longest one execution may take.
const TIMEOUT: Duration = Duration::from_mins(1);

/// The refusal of a bounded host that has no slot free.
fn full(what: &str) -> WyrdError {
    WyrdError::VerificationStagingFull {
        message: format!("the benchmark host has no free {what} slot"),
        details: json!({}),
    }
}

/// The resolved target every execution runs.
#[derive(Clone)]
pub(crate) struct Target {
    /// Exact Verifier reference.
    verifier: CardRef,
    /// The empty Verifier's spec.
    spec: Arc<VerifierSpec>,
    /// Exact subject reference.
    subject: CardRef,
}

/// Executors of a host whose Verifier delegates no block; each refuses, so an
/// execution that reached one could not be read as the empty Verifier's.
struct Undelegated;

#[async_trait]
impl ActionExecutor for Undelegated {
    /// Refuse the action.
    ///
    /// # Errors
    /// Always returns [`BlockError::Terminal`].
    async fn execute(&self, _call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        Err(BlockError::Terminal {
            reason: "the benchmark host runs no action".to_owned(),
        })
    }
}

#[async_trait]
impl CheckExecutor for Undelegated {
    /// Refuse the check.
    ///
    /// # Errors
    /// Always returns [`BlockError::Terminal`].
    async fn execute(&self, _call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        Err(BlockError::Terminal {
            reason: "the benchmark host runs no delegated check".to_owned(),
        })
    }
}

/// The resolved target and the execution capacity.
pub(crate) struct Resources {
    /// The one target.
    target: Target,
    /// Free executions, at most [`CAPACITY`].
    capacity: Arc<Semaphore>,
    /// The executors every graph binds.
    blocks: Arc<Undelegated>,
    /// The trace source every graph binds; the empty Verifier reads none.
    traces: Arc<InMemoryTraceSource>,
}

impl Resources {
    /// Resources with every execution free.
    ///
    /// # Errors
    /// Returns a target that is not valid.
    pub(crate) fn new() -> Result<Self, serde_json::Error> {
        let reference = |kind: &str| {
            serde_json::from_value::<CardRef>(json!({
                "kind": kind, "name": "engine-benchmark", "version": "1.0.0",
                "uid": uuid::Uuid::now_v7(),
            }))
        };
        Ok(Self {
            target: Target {
                verifier: reference("Verifier")?,
                spec: Arc::new(serde_json::from_value(json!({}))?),
                subject: reference("Service")?,
            },
            capacity: Arc::new(Semaphore::new(CAPACITY)),
            blocks: Arc::new(Undelegated),
            traces: Arc::new(InMemoryTraceSource::default()),
        })
    }

    /// A request for the target over no input.
    ///
    /// # Errors
    /// Returns a request that is not valid.
    pub(crate) fn request(&self) -> Result<VerificationRequest, serde_json::Error> {
        serde_json::from_value(json!({
            "verifier_card_uid": self.target.verifier.uid,
            "card_uid": self.target.subject.uid,
        }))
    }

    /// Hold every free execution until the permit drops; `None` unless all of
    /// them are free.
    #[cfg(test)]
    pub(crate) fn hold_capacity(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.capacity)
            .try_acquire_many_owned(u32::try_from(CAPACITY).ok()?)
            .ok()
    }
}

impl ExecutionResources<()> for Resources {
    type Target = Target;
    type Permit = OwnedSemaphorePermit;

    /// [`TIMEOUT`].
    fn direct_timeout(&self) -> Duration {
        TIMEOUT
    }

    /// Admit the one tenant.
    ///
    /// # Errors
    /// Never fails.
    fn admit_tenant(&self, _call: &()) -> impl Future<Output = Result<(), WyrdError>> + Send {
        std::future::ready(Ok(()))
    }

    /// The already resolved target.
    ///
    /// # Errors
    /// Never fails.
    fn resolve(
        &self,
        _call: &(),
        _request: &VerificationRequest,
    ) -> impl Future<Output = Result<Target, WyrdError>> + Send {
        std::future::ready(Ok(self.target.clone()))
    }

    /// Every field of `target`.
    fn target(target: &Target) -> DirectTarget<'_> {
        DirectTarget {
            verifier: &target.verifier,
            spec: &target.spec,
            subject: &target.subject,
        }
    }

    /// Allow the one caller.
    ///
    /// # Errors
    /// Never fails.
    fn authorize(
        &self,
        _call: &(),
        _request: &VerificationRequest,
        _execution_id: ExecutionId,
        _target: Option<&Target>,
    ) -> Result<(), WyrdError> {
        Ok(())
    }

    /// Admit the empty input.
    ///
    /// # Errors
    /// Never fails.
    fn admit_ingress(&self, _call: &()) -> impl Future<Output = Result<(), WyrdError>> + Send {
        std::future::ready(Ok(()))
    }

    /// Take one free execution.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when none is free.
    fn admit_capacity(&self, _call: &()) -> Result<OwnedSemaphorePermit, WyrdError> {
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| full("execution"))
    }

    /// The production graph over [`Undelegated`] executors.
    ///
    /// # Errors
    /// Never fails.
    fn bind(
        &self,
        _call: &(),
        _request: &VerificationRequest,
        _target: &Target,
    ) -> Result<VerificationGraph, WyrdError> {
        Ok(VerificationGraph::new(
            Arc::clone(&self.blocks) as Arc<dyn ActionExecutor>,
            Arc::clone(&self.blocks) as Arc<dyn CheckExecutor>,
            Arc::clone(&self.traces) as _,
            NonZeroUsize::MIN,
        ))
    }

    /// `future` itself.
    fn scope<F, T>(&self, _call: &(), future: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        future
    }
}

/// Bounded recording that counts each execution it was handed.
pub(crate) struct Recording {
    /// Free records, at most [`RECORD_SLOTS`].
    slots: Arc<Semaphore>,
    /// Executions recorded since the process started.
    recorded: Arc<AtomicU64>,
}

impl Recording {
    /// Empty recording that adds each execution to `recorded`.
    pub(crate) fn new(recorded: Arc<AtomicU64>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(RECORD_SLOTS)),
            recorded,
        }
    }
}

impl VerificationRecording for Recording {
    type Call<'a> = ();
    type Reservation = OwnedSemaphorePermit;
    type InputReservation = ();
    type CheckpointReservation = ();

    /// Take the records one execution needs.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when they are not free.
    fn reserve(&self, _call: &()) -> Result<OwnedSemaphorePermit, WyrdError> {
        Arc::clone(&self.slots)
            .try_acquire_many_owned(RECORDS)
            .map_err(|_| full("record"))
    }

    /// Count the execution and free its records.
    fn record(&self, _call: &(), _reservation: OwnedSemaphorePermit, _record: DirectRecord<'_>) {
        self.recorded.fetch_add(1, Ordering::Relaxed);
    }

    /// Refuse: nothing is queued here.
    ///
    /// # Errors
    /// Always returns [`WyrdError::VerificationStagingFull`].
    fn reserve_input(&self) -> Result<(), WyrdError> {
        Err(full("queue"))
    }

    /// Nothing to reserve: a direct execution keeps no checkpoint.
    fn reserve_checkpoint(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
}

/// The queue of a host that only runs direct executions: it admits nothing
/// and has nothing to claim.
pub(crate) struct NoQueue;

impl VerificationQueue for NoQueue {
    type Reservation = ();
    type Admission = ();
    type Lease = ();
    type Late<'a> = ();
    type Completion = ();
    type Error = &'static str;
    type Worker = ();

    /// Refuse the reservation.
    ///
    /// # Errors
    /// Always returns [`WyrdError::VerificationStagingFull`].
    fn reserve(&self) -> Result<(), WyrdError> {
        Err(full("queue"))
    }

    /// Nothing: no reservation exists to admit with.
    fn admit((): (), _tenant: DataTenantId, (): ()) {}

    /// Report the lease stale: none was given out.
    ///
    /// # Errors
    /// Never fails.
    fn settle(
        _lease: &mut (),
        _settlement: &ClaimSettlement<()>,
    ) -> impl Future<Output = Result<Settled, &'static str>> + Send {
        std::future::ready(Ok(Settled::Stale))
    }

    /// Finish at once: there is nothing to claim.
    fn run_claims(
        &self,
        _worker: &Arc<()>,
        _stop: CancellationToken,
    ) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }

    /// Finish at once: there is nothing to renew.
    fn run_renewals(
        &self,
        _worker: &(),
        _stop: CancellationToken,
    ) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }

    /// Report the lease stale: none was given out.
    ///
    /// # Errors
    /// Never fails.
    fn release(
        _late: Self::Late<'_>,
    ) -> impl Future<Output = Result<Settled, &'static str>> + Send {
        std::future::ready(Ok(Settled::Stale))
    }
}
