//! The process engine over an in-memory host: real graph runs, stored
//! records, acknowledged queue admission and bounded capacity, with no server.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use wyrd_spec::card::verifier::{Action, Check};
use wyrd_spec::ids::{CardUid, VerificationResultId};
use wyrd_spec::verification::state::TerminalSelection;

use super::*;
use vala_verify_eval::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CheckExecutor, CheckOutput,
    InMemoryTraceSource,
};

mod worker;

/// The host's direct execution timeout, which also bounds a queued execution
/// from its admission.
const TIMEOUT: Duration = Duration::from_mins(1);

/// Records one execution stages: its input and its result.
const SLOTS: u32 = 2;

/// One request's context: whether its caller may run Verifiers.
pub(crate) struct Caller {
    /// Whether [`ExecutionResources::authorize`] allows the caller.
    may_run: bool,
}

/// A caller allowed to run every Verifier.
const RUNNER: Caller = Caller { may_run: true };

/// The target the in-memory host resolves.
#[derive(Clone)]
struct MemoryTarget {
    /// Exact Verifier reference.
    verifier: CardRef,
    /// The Verifier's spec.
    spec: Arc<VerifierSpec>,
    /// Exact subject reference.
    subject: CardRef,
}

/// Block executors of a host without delegated work: an action never
/// finishes and a delegated check is refused.
struct Undelegated;

#[async_trait]
impl ActionExecutor for Undelegated {
    /// Wait forever.
    ///
    /// # Errors
    /// Never returns.
    async fn execute(&self, _call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        std::future::pending().await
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
            reason: "this host runs no delegated check".to_owned(),
        })
    }
}

/// In-memory targets, budget and capacity.
struct MemoryResources {
    /// The one registered target; `None` resolves nothing.
    target: Option<MemoryTarget>,
    /// Whether the workspace may start new work.
    standing: bool,
    /// How long a lookup takes.
    lookup: Duration,
    /// Whether the ingress budget admits work.
    ingress: bool,
    /// Direct execution capacity.
    capacity: Arc<Semaphore>,
    /// Every stage the engine reached, in order.
    stages: Mutex<Vec<&'static str>>,
}

impl MemoryResources {
    /// Resources for `spec` with one free direct execution.
    ///
    /// # Panics
    /// Panics when `spec` is not a valid Verifier spec.
    fn new(spec: Value) -> Self {
        Self {
            target: Some(MemoryTarget {
                verifier: reference("Verifier"),
                spec: Arc::new(serde_json::from_value(spec).expect("Verifier spec")),
                subject: reference("Service"),
            }),
            standing: true,
            lookup: Duration::ZERO,
            ingress: true,
            capacity: Arc::new(Semaphore::new(1)),
            stages: Mutex::default(),
        }
    }

    /// Note that the engine reached `stage`.
    ///
    /// # Panics
    /// Panics when another stage panicked while holding the lock.
    fn reached(&self, stage: &'static str) {
        self.stages.lock().expect("stages").push(stage);
    }
}

impl ExecutionResources<Caller> for MemoryResources {
    type Target = MemoryTarget;
    type Permit = OwnedSemaphorePermit;

    /// [`TIMEOUT`].
    fn direct_timeout(&self) -> Duration {
        TIMEOUT
    }

    /// Admit while the workspace is in good standing.
    ///
    /// # Errors
    /// Returns [`WyrdError::ResourceBudgetExceeded`] when it is not.
    fn admit_tenant(&self, _call: &Caller) -> impl Future<Output = Result<(), WyrdError>> + Send {
        self.reached("tenant");
        std::future::ready(if self.standing {
            Ok(())
        } else {
            Err(WyrdError::ResourceBudgetExceeded {
                message: "the workspace may start no new work".to_owned(),
                details: json!({}),
            })
        })
    }

    /// The registered target, after the lookup delay.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationTargetNotFound`] without one.
    async fn resolve(
        &self,
        _call: &Caller,
        _request: &VerificationRequest,
    ) -> Result<MemoryTarget, WyrdError> {
        self.reached("resolve");
        tokio::time::sleep(self.lookup).await;
        self.target
            .clone()
            .ok_or_else(|| WyrdError::VerificationTargetNotFound {
                message: "no such target".to_owned(),
                details: json!({}),
            })
    }

    /// Every field of `target`.
    fn target(target: &MemoryTarget) -> DirectTarget<'_> {
        DirectTarget {
            verifier: &target.verifier,
            spec: &target.spec,
            subject: &target.subject,
        }
    }

    /// Allow exactly a caller that may run Verifiers.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] for any other caller.
    fn authorize(
        &self,
        call: &Caller,
        _request: &VerificationRequest,
        _execution_id: ExecutionId,
        _target: Option<&MemoryTarget>,
    ) -> Result<(), WyrdError> {
        self.reached("authorize");
        if call.may_run {
            return Ok(());
        }
        Err(WyrdError::PermissionDeniedRbac {
            message: "denied".to_owned(),
            details: json!({}),
        })
    }

    /// Admit while the budget is open.
    ///
    /// # Errors
    /// Returns [`WyrdError::ResourceBudgetExceeded`] when it is closed.
    fn admit_ingress(&self, _call: &Caller) -> impl Future<Output = Result<(), WyrdError>> + Send {
        self.reached("ingress");
        std::future::ready(if self.ingress {
            Ok(())
        } else {
            Err(WyrdError::ResourceBudgetExceeded {
                message: "ingress is exhausted".to_owned(),
                details: json!({}),
            })
        })
    }

    /// Take the one direct execution.
    ///
    /// # Errors
    /// Returns [`WyrdError::ServiceUnavailable`] while it is taken.
    fn admit_capacity(&self, _call: &Caller) -> Result<OwnedSemaphorePermit, WyrdError> {
        self.reached("capacity");
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| WyrdError::ServiceUnavailable {
                message: "no direct execution is free".to_owned(),
                details: json!({}),
            })
    }

    /// The production graph over [`Undelegated`] executors.
    ///
    /// # Errors
    /// Never fails.
    fn bind(
        &self,
        _call: &Caller,
        _request: &VerificationRequest,
        _target: &MemoryTarget,
    ) -> Result<VerificationGraph, WyrdError> {
        self.reached("bind");
        let blocks = Arc::new(Undelegated);
        Ok(VerificationGraph::new(
            Arc::clone(&blocks) as Arc<dyn ActionExecutor>,
            blocks,
            Arc::new(InMemoryTraceSource::default()),
            NonZeroUsize::MIN,
        ))
    }

    /// `future` itself.
    fn scope<F, T>(&self, _call: &Caller, future: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        self.reached("scope");
        future
    }
}

/// One stored execution, exactly as the engine recorded it.
struct Stored {
    /// The recorded execution identity.
    execution_id: ExecutionId,
    /// The recorded original inputs.
    inputs: Value,
    /// The recorded ordered detail with engine-added evidence.
    outcome: Value,
}

/// One staged input of a queued execution, holding its record slot until it
/// is acknowledged or lost.
struct StagedInput {
    /// The tenant the input was staged for.
    tenant: DataTenantId,
    /// The input record.
    input: &'static str,
    /// Admits the execution this input belongs to.
    acknowledged: Box<dyn FnOnce(DataTenantId) + Send>,
    /// The input's record slot.
    _slot: OwnedSemaphorePermit,
}

/// Storage that holds every write until a test releases it.
pub(crate) struct MemoryWrites<T> {
    /// One permit per write to answer.
    pub(crate) release: Semaphore,
    /// Notified as each write arrives.
    pub(crate) arrived: Notify,
    /// Whether the next answered write is refused.
    pub(crate) refuse: AtomicBool,
    /// Every write that reached storage, answered or not, in order.
    offered: Mutex<Vec<T>>,
    /// Every accepted write, in order.
    accepted: Mutex<Vec<T>>,
}

/// Stored state revisions, by number.
pub(crate) type MemoryCheckpoints = MemoryWrites<(i64, Value)>;

impl<T> Default for MemoryWrites<T> {
    /// Empty storage that answers nothing yet.
    fn default() -> Self {
        Self {
            release: Semaphore::new(0),
            arrived: Notify::new(),
            refuse: AtomicBool::new(false),
            offered: Mutex::default(),
            accepted: Mutex::default(),
        }
    }
}

impl<T: Clone> MemoryWrites<T> {
    /// Every write that reached storage, in order.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    pub(crate) fn offered(&self) -> Vec<T> {
        self.offered.lock().expect("offered writes").clone()
    }

    /// Every accepted write, in order.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    pub(crate) fn accepted(&self) -> Vec<T> {
        self.accepted.lock().expect("accepted writes").clone()
    }

    /// Store `value` once the test releases it, and return whether it was
    /// accepted.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    async fn write(&self, value: T) -> bool {
        self.offered
            .lock()
            .expect("offered writes")
            .push(value.clone());
        self.arrived.notify_one();
        let Ok(answer) = self.release.acquire().await else {
            return false;
        };
        answer.forget();
        if self.refuse.swap(false, Ordering::SeqCst) {
            return false;
        }
        self.accepted.lock().expect("accepted writes").push(value);
        true
    }
}

/// In-memory recording holding [`SLOTS`] records at most; clones share it.
#[derive(Clone)]
pub(crate) struct MemoryRecording {
    /// Free record slots.
    slots: Arc<Semaphore>,
    /// Every stored execution, oldest first.
    stored: Arc<Mutex<Vec<Stored>>>,
    /// Queued inputs staged and not yet durable, oldest first.
    staged: Arc<Mutex<Vec<StagedInput>>>,
    /// Stored revisions of claimed executions' state.
    pub(crate) checkpoints: Arc<MemoryCheckpoints>,
    /// Stored results of claimed executions.
    pub(crate) results: Arc<MemoryWrites<TerminalSelection>>,
}

impl MemoryRecording {
    /// Take the staged `input` out of the recording, for the test to
    /// acknowledge or lose.
    ///
    /// # Panics
    /// Panics when no such input is staged.
    fn take(&self, input: &str) -> StagedInput {
        let mut staged = self.staged.lock().expect("staged inputs");
        let position = staged
            .iter()
            .position(|staged| staged.input == input)
            .expect("the input is staged");
        staged.remove(position)
    }

    /// Make the staged `input` durable and acknowledge it.
    ///
    /// # Panics
    /// Panics when no such input is staged.
    fn acknowledge(&self, input: &str) {
        let staged = self.take(input);
        (staged.acknowledged)(staged.tenant);
    }
}

impl Default for MemoryRecording {
    /// Room for one execution's records.
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SLOTS as usize)),
            stored: Arc::default(),
            staged: Arc::default(),
            checkpoints: Arc::default(),
            results: Arc::default(),
        }
    }
}

impl VerificationRecording for MemoryRecording {
    type Call<'a> = Caller;
    type Reservation = OwnedSemaphorePermit;
    type Input = &'static str;
    type InputReservation = OwnedSemaphorePermit;
    type CheckpointReservation = OwnedSemaphorePermit;
    type Result = TerminalSelection;

    /// Take both slots, or neither.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when fewer are free.
    fn reserve(&self, _call: &Caller) -> Result<OwnedSemaphorePermit, WyrdError> {
        Arc::clone(&self.slots)
            .try_acquire_many_owned(SLOTS)
            .map_err(|_| WyrdError::VerificationStagingFull {
                message: "no record slots are free".to_owned(),
                details: json!({}),
            })
    }

    /// Store the record's values and free its slots.
    ///
    /// # Panics
    /// Panics when a value does not serialize or the store is poisoned.
    fn record(&self, _call: &Caller, _held: OwnedSemaphorePermit, record: DirectRecord<'_>) {
        self.stored.lock().expect("store").push(Stored {
            execution_id: record.execution_id,
            inputs: serde_json::to_value(&record.request.inputs).expect("inputs serialize"),
            outcome: serde_json::to_value(record.outcome).expect("outcome serializes"),
        });
    }

    /// Take one slot.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when none is free.
    fn reserve_input(&self) -> Result<OwnedSemaphorePermit, WyrdError> {
        one_slot(&self.slots, "recording")
    }

    /// Hold `input` until the test acknowledges or loses it.
    ///
    /// # Panics
    /// Panics when the staged inputs are poisoned.
    fn stage_input(
        &self,
        slot: OwnedSemaphorePermit,
        tenant: DataTenantId,
        input: &'static str,
        acknowledged: impl FnOnce(DataTenantId) + Send + 'static,
    ) {
        self.staged
            .lock()
            .expect("staged inputs")
            .push(StagedInput {
                tenant,
                input,
                acknowledged: Box::new(acknowledged),
                _slot: slot,
            });
    }

    /// Take one slot, waiting until one is free.
    ///
    /// # Panics
    /// Panics when the slots are closed, which nothing does.
    async fn reserve_checkpoint(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .expect("the slots stay open")
    }

    /// Store the encoded revision once the test releases it, holding `record`
    /// with its charge until then.
    ///
    /// # Panics
    /// Panics when the state does not encode or the storage is poisoned.
    async fn record_checkpoint(
        &self,
        _slot: OwnedSemaphorePermit,
        record: CheckpointRecord,
    ) -> bool {
        let value = vala_verify_history::encode(&record.state).expect("the state encodes");
        self.checkpoints.write((record.revision, value)).await
    }

    /// Store `result` on one slot once the test releases it.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    async fn record_result(&self, _tenant: DataTenantId, result: TerminalSelection) -> bool {
        let _slot = self.reserve_checkpoint().await;
        self.results.write(result).await
    }
}

/// Take one permit of `slots`, naming `owner` in the refusal.
///
/// # Errors
/// Returns [`WyrdError::VerificationStagingFull`] when none is free.
fn one_slot(slots: &Arc<Semaphore>, owner: &str) -> Result<OwnedSemaphorePermit, WyrdError> {
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| WyrdError::VerificationStagingFull {
            message: format!("no {owner} slot is free"),
            details: json!({}),
        })
}

/// Attempts the in-memory queue gives one execution.
const ATTEMPTS: u32 = 3;

/// How long one claim or renewal holds an execution.
const LEASE: Duration = Duration::from_secs(10);

/// One admitted execution that has not ended, exactly as the queue stores it.
#[derive(Clone)]
struct Queued {
    /// Its identity, which every claim of it keeps.
    execution_id: ExecutionId,
    /// Its tenant.
    tenant: DataTenantId,
    /// What was admitted.
    admission: &'static str,
    /// When it was admitted, which starts its deadline.
    admitted: Instant,
    /// Attempts spent, the one of a held lease included.
    attempts: u32,
    /// Whether any claim ever leased it.
    leased: bool,
    /// The token of the claim holding it; `None` while it is runnable.
    token: Option<uuid::Uuid>,
    /// When the held lease expires unless renewed.
    expires: Instant,
}

impl Queued {
    /// Whether `token` holds this execution under an unexpired lease.
    fn held_by(&self, token: uuid::Uuid) -> bool {
        self.token == Some(token) && self.expires > Instant::now()
    }
}

/// Every admitted execution, and what settled the claimed ones.
#[derive(Default)]
pub(crate) struct Executions {
    /// Executions that have not ended, in admission order.
    queued: Vec<Queued>,
    /// Every committed settlement, in order.
    settled: Vec<ClaimSettlement<VerificationResultId>>,
    /// How many of the next settlements fail to commit.
    failures: usize,
    /// Settlements offered, failed ones included.
    offers: usize,
}

/// In-memory queue holding [`SLOTS`] unadmitted executions at most; clones
/// share it.
#[derive(Clone)]
pub(crate) struct MemoryQueue {
    /// Free queue slots.
    slots: Arc<Semaphore>,
    /// What has been admitted.
    executions: Arc<Mutex<Executions>>,
}

/// One claimed in-memory execution under the token that claimed it.
pub(crate) struct MemoryLease {
    /// The queue's executions.
    executions: Arc<Mutex<Executions>>,
    /// The claim's token.
    token: uuid::Uuid,
}

impl Default for MemoryQueue {
    /// An empty queue.
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SLOTS as usize)),
            executions: Arc::default(),
        }
    }
}

impl MemoryQueue {
    /// A queue with one runnable execution.
    ///
    /// # Panics
    /// Panics when the fresh queue refuses a slot.
    pub(crate) fn holding(admission: &'static str) -> Self {
        let queue = Self::default();
        let slot = queue.reserve().expect("a free slot");
        Self::admit(slot, DataTenantId::new_v7(), admission);
        queue
    }

    /// The runnable executions, in admission order.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn runnable(&self) -> Vec<(DataTenantId, &'static str)> {
        let executions = self.executions.lock().expect("queue");
        executions
            .queued
            .iter()
            .filter(|queued| queued.token.is_none())
            .map(|queued| (queued.tenant, queued.admission))
            .collect()
    }

    /// Claim the oldest runnable execution under a fresh token, spending an
    /// attempt.
    ///
    /// # Panics
    /// Panics when none is runnable or the queue is poisoned.
    pub(crate) fn claim(&self) -> MemoryLease {
        self.try_claim().expect("a runnable execution").0
    }

    /// Claim the oldest execution that is runnable, or whose lease expired,
    /// under a fresh token, spending an attempt. Returns it as this claim
    /// found it, that attempt included; `None` when there is none.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn try_claim(&self) -> Option<(MemoryLease, Queued)> {
        let token = uuid::Uuid::new_v4();
        let now = Instant::now();
        let mut executions = self.executions.lock().expect("queue");
        let queued = executions
            .queued
            .iter_mut()
            .find(|queued| queued.token.is_none() || queued.expires <= now)?;
        queued.token = Some(token);
        queued.expires = now + LEASE;
        queued.attempts += 1;
        let claimed = queued.clone();
        queued.leased = true;
        let lease = MemoryLease {
            executions: Arc::clone(&self.executions),
            token,
        };
        Some((lease, claimed))
    }

    /// Extend the unexpired lease `token` holds, and return whether it still
    /// holds one.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn renew(&self, token: uuid::Uuid) -> bool {
        let mut executions = self.executions.lock().expect("queue");
        let held = executions
            .queued
            .iter_mut()
            .find(|queued| queued.held_by(token));
        held.is_some_and(|queued| {
            queued.expires = Instant::now() + LEASE;
            true
        })
    }

    /// Expire every held lease, so its execution is runnable again.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn expire(&self) {
        for queued in &mut self.executions.lock().expect("queue").queued {
            queued.token = None;
        }
    }

    /// Fail the next `count` settlements.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn fail_next(&self, count: usize) {
        self.executions.lock().expect("queue").failures = count;
    }

    /// Settlements offered, failed ones included.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn offers(&self) -> usize {
        self.executions.lock().expect("queue").offers
    }

    /// Every committed settlement, in order.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn settled(&self) -> Vec<ClaimSettlement<VerificationResultId>> {
        self.executions.lock().expect("queue").settled.clone()
    }
}

impl VerificationQueue for MemoryQueue {
    type Reservation = (OwnedSemaphorePermit, Arc<Mutex<Executions>>);
    type Admission = &'static str;
    type Lease = MemoryLease;
    type Late<'a> = &'a mut MemoryLease;
    type Completion = VerificationResultId;
    type Error = &'static str;
    type Worker = worker::MemoryWorker;

    /// Take one slot.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when none is free.
    fn reserve(&self) -> Result<Self::Reservation, WyrdError> {
        Ok((
            one_slot(&self.slots, "queue")?,
            Arc::clone(&self.executions),
        ))
    }

    /// Make `admission` runnable and free its slot.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn admit(
        (_slot, executions): Self::Reservation,
        tenant: DataTenantId,
        admission: &'static str,
    ) {
        executions.lock().expect("queue").queued.push(Queued {
            execution_id: ExecutionId::new_v7(),
            tenant,
            admission,
            admitted: Instant::now(),
            attempts: 0,
            leased: false,
            token: None,
            expires: Instant::now(),
        });
    }

    /// End or requeue the execution `lease`'s token still holds unexpired,
    /// giving back the attempt of a deferral, park or release.
    ///
    /// # Errors
    /// Returns a failure while [`MemoryQueue::fail_next`] ones remain.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn settle(
        lease: &mut MemoryLease,
        settlement: &ClaimSettlement<VerificationResultId>,
    ) -> impl Future<Output = Result<Settled, &'static str>> {
        let mut executions = lease.executions.lock().expect("queue");
        executions.offers += 1;
        if executions.failures > 0 {
            executions.failures -= 1;
            return std::future::ready(Err("the queue is unavailable"));
        }
        let Some(held) = executions
            .queued
            .iter()
            .position(|queued| queued.held_by(lease.token))
        else {
            return std::future::ready(Ok(Settled::Stale));
        };
        let attempts = executions.queued[held].attempts;
        let (settled, spent) = match settlement {
            ClaimSettlement::Complete(_) => (Settled::Completed, None),
            ClaimSettlement::Terminate(status, _) => (Settled::Terminated(*status), None),
            ClaimSettlement::Requeue(Requeue::Retry(_)) if attempts >= ATTEMPTS => {
                (Settled::Exhausted, None)
            }
            ClaimSettlement::Requeue(Requeue::Retry(_)) => (Settled::Retrying, Some(attempts)),
            ClaimSettlement::Requeue(Requeue::Defer(_)) => (Settled::Deferred, Some(attempts - 1)),
            ClaimSettlement::Requeue(Requeue::Park(_)) => (Settled::Parked, Some(attempts - 1)),
            ClaimSettlement::Release => (Settled::Released, Some(attempts - 1)),
        };
        if let Some(attempts) = spent {
            let queued = &mut executions.queued[held];
            queued.attempts = attempts;
            queued.token = None;
        } else {
            executions.queued.remove(held);
        }
        executions.settled.push(settlement.clone());
        std::future::ready(Ok(settled))
    }

    /// Run each claim on its own task until `stop`, then drain.
    ///
    /// # Panics
    /// As [`worker::MemoryWorker::run_claims`].
    async fn run_claims(&self, worker: &Arc<worker::MemoryWorker>, stop: CancellationToken) {
        worker.run_claims(self, stop).await;
    }

    /// Renew the worker's leases until `stop`.
    ///
    /// # Panics
    /// As [`worker::MemoryWorker::run_renewals`].
    async fn run_renewals(&self, worker: &worker::MemoryWorker, stop: CancellationToken) {
        worker.run_renewals(self, stop).await;
    }

    /// Settle `late` as released.
    ///
    /// # Errors
    /// As [`Self::settle`].
    ///
    /// # Panics
    /// As [`Self::settle`].
    async fn release(late: Self::Late<'_>) -> Result<Settled, &'static str> {
        Self::settle(late, &ClaimSettlement::Release).await
    }
}

/// The engine over the in-memory host.
type MemoryEngine = VerificationEngine<MemoryResources, MemoryRecording, MemoryQueue>;

/// The engine over `resources` with empty recording and queue.
fn hosted(resources: MemoryResources) -> MemoryEngine {
    VerificationEngine::new(
        resources,
        MemoryRecording::default(),
        MemoryQueue::default(),
    )
}

/// The exact reference of the static `kind` Card.
///
/// # Panics
/// Panics when the static reference is invalid.
pub(crate) fn reference(kind: &str) -> CardRef {
    serde_json::from_value(json!({
        "kind": kind, "name": "direct", "version": "1.0.0",
        "uid": CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a v7 UUID is a Card UID"),
    }))
    .expect("static reference")
}

/// The pinned assertion that the inline `answer` equals 1.
fn answer_is_one() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
        }]
    })
}

/// A Verifier whose one step never finishes, limited to `timeout` seconds.
fn unfinished(timeout: Option<u32>) -> Value {
    let mut spec = json!({
        "steps": [{
            "id": "wait",
            "action": { "kind": "code", "entrypoint": "f",
                        "source": { "inline": "def f():\n    pass" } }
        }],
        "requirements": [{
            "id": "waited", "statement": "The step answers.",
            "check": { "kind": "assert", "path": "steps.wait.output", "operator": "is_not_null" }
        }]
    });
    if let Some(seconds) = timeout {
        spec["limits"] = json!({ "timeout_seconds": seconds });
    }
    spec
}

/// A request over the JSON `inputs`.
///
/// # Panics
/// Panics when an input is not a valid declaration.
fn request(inputs: Value) -> VerificationRequest {
    let uid = || CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a v7 UUID is a Card UID");
    serde_json::from_value(json!({
        "verifier_card_uid": uid(), "card_uid": uid(), "inputs": inputs,
    }))
    .expect("a valid request")
}

/// The `answer` declaration of `value`.
fn answer(value: u64) -> Value {
    json!({ "answer": { "kind": "json", "value": value } })
}

/// Assert `engine` holds no reservation or capacity and stored nothing.
///
/// # Panics
/// Panics when anything is still held or stored.
fn assert_released(engine: &MemoryEngine, case: &str) {
    assert_eq!(
        engine.recording.slots.available_permits(),
        SLOTS as usize,
        "{case}: the reservation is released once"
    );
    assert_eq!(
        engine.resources.capacity.available_permits(),
        1,
        "{case}: the capacity is released once"
    );
    assert!(
        engine.recording.stored.lock().expect("store").is_empty(),
        "{case}: nothing is recorded"
    );
}

/// One engine judges the pinned assertion with the production graph: 1
/// passes and 2 fails, each call under its own identity, answering the
/// compact form of the ordered detail it stored beside the original input.
///
/// # Panics
/// Panics when a verdict, identity, or stored value differs.
#[tokio::test]
async fn assertions_judge_and_record_without_a_server() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let mut ids = BTreeSet::new();
    for (value, verdict, reason) in [
        (1, "passed", "the comparison held"),
        (2, "failed", "operator Equals returned false"),
        (1, "passed", "the comparison held"),
    ] {
        let result = engine
            .execute(&RUNNER, request(answer(value)), Instant::now())
            .await
            .expect("the Verifier judges");
        assert_eq!(result.verifier, target.verifier);
        assert_eq!(result.subject, target.subject);
        assert!(
            ids.insert(result.execution_id.to_string()),
            "a fresh identity"
        );

        let requirement = json!({
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "outcome": verdict,
            "reason": reason,
            "actual": value,
        });
        assert_eq!(
            serde_json::to_value(&result.outcome).expect("outcome serializes"),
            json!({ "verdict": verdict, "requirements": [requirement] })
        );
        let mut detail = requirement;
        detail["check"] = answer_is_one()["requirements"][0]["check"].clone();
        let stored = engine.recording.stored.lock().expect("store").pop();
        let stored = stored.expect("one record per call");
        assert_eq!(stored.execution_id, result.execution_id);
        assert_eq!(stored.inputs, answer(value), "the original input");
        assert_eq!(
            stored.outcome,
            json!({
                "verdict": verdict, "requirements": [detail], "steps": [], "evidence": {},
            })
        );
        assert_released(&engine, verdict);
    }
}

/// Refusals come in order and leave nothing behind: a target or permission
/// refusal before anything is reserved, both record slots together before
/// the ingress budget is asked, then ingress, capacity, and input
/// conformance, each releasing what was taken before it.
///
/// # Panics
/// Panics when a refusal, its order, or what it leaves held differs.
#[tokio::test]
async fn refusals_come_in_order_and_release_everything() {
    let denied = Caller { may_run: false };
    let judged = [
        "tenant",
        "resolve",
        "authorize",
        "ingress",
        "capacity",
        "bind",
        "scope",
    ];

    // A refused workspace is not told that its target does not exist.
    let engine = hosted(MemoryResources {
        standing: false,
        target: None,
        ..MemoryResources::new(answer_is_one())
    });
    let code = "WYRD_USAGE_429_BUDGET_EXCEEDED";
    refused(&engine, &RUNNER, answer(1), "refused", code, &judged[..1]).await;
    assert_released(&engine, code);

    // No target: the reason is only for a caller that may run something.
    for (caller, code) in [
        (&RUNNER, "WYRD_VERIFICATION_404_TARGET_NOT_FOUND"),
        (&denied, "WYRD_PERMISSION_403_DENIED_RBAC"),
    ] {
        let resources = MemoryResources {
            target: None,
            ..MemoryResources::new(answer_is_one())
        };
        let engine = hosted(resources);
        refused(&engine, caller, answer(1), "refused", code, &judged[..3]).await;
        assert_released(&engine, code);
    }

    let engine = |ingress| {
        hosted(MemoryResources {
            ingress,
            ..MemoryResources::new(answer_is_one())
        })
    };
    let open = engine(true);
    let code = "WYRD_PERMISSION_403_DENIED_RBAC";
    refused(&open, &denied, answer(1), "refused", code, &judged[..3]).await;
    assert_released(&open, code);

    // One free slot of two is full, whatever the later stages would say.
    let closed = engine(false);
    let slot = Arc::clone(&closed.recording.slots).try_acquire_owned();
    let code = "WYRD_VERIFICATION_429_STAGING_FULL";
    refused(&closed, &RUNNER, answer(1), "refused", code, &judged[..3]).await;
    assert_eq!(
        closed.recording.slots.available_permits(),
        1,
        "the free slot was not taken alone"
    );
    drop(slot);
    let code = "WYRD_USAGE_429_BUDGET_EXCEEDED";
    refused(&closed, &RUNNER, answer(1), "refused", code, &judged[..4]).await;
    assert_released(&closed, code);

    let running = Arc::clone(&open.resources.capacity).try_acquire_owned();
    let code = "WYRD_SERVER_503_SERVICE_UNAVAILABLE";
    refused(&open, &RUNNER, answer(1), "unavailable", code, &judged[..5]).await;
    drop(running);
    assert_released(&open, code);
    let undeclared = json!({ "other": { "kind": "json", "value": 1 } });
    let code = "WYRD_VERIFICATION_400_INPUT_INVALID";
    refused(&open, &RUNNER, undeclared, "refused", code, &judged).await;
    assert_released(&open, code);
}

/// Assert `engine` refuses `caller`'s `inputs` as `outcome` with `code` after
/// reaching exactly `stages`.
///
/// # Panics
/// Panics when the call succeeds or any of them differs.
async fn refused(
    engine: &MemoryEngine,
    caller: &Caller,
    inputs: Value,
    outcome: &str,
    code: &str,
    stages: &[&str],
) {
    engine.resources.stages.lock().expect("stages").clear();
    let error = engine
        .execute(caller, request(inputs), Instant::now())
        .await
        .expect_err("the call is refused");
    assert_eq!(error.outcome(), outcome, "{code}");
    assert_eq!(WyrdError::from(error).code(), code);
    assert_eq!(
        *engine.resources.stages.lock().expect("stages"),
        stages,
        "{code}"
    );
}

/// The deadline counts from arrival, target loading included, and the
/// Verifier's limit can only bring it forward; either expiry releases
/// everything and records nothing.
///
/// # Panics
/// Panics when a call ends at another time or anything stays held.
#[tokio::test(start_paused = true)]
async fn deadlines_run_from_arrival_and_only_tighten() {
    for (limit, lookup, ends) in [
        (None, 30, TIMEOUT),
        (Some(45), 30, Duration::from_secs(45)),
        (Some(90), 30, TIMEOUT),
        (None, 90, TIMEOUT),
    ] {
        let resources = MemoryResources {
            lookup: Duration::from_secs(lookup),
            ..MemoryResources::new(unfinished(limit))
        };
        let engine = hosted(resources);
        let arrived = Instant::now();
        // The request already spent ten seconds before the engine saw it.
        tokio::time::advance(Duration::from_secs(10)).await;
        let error = engine
            .execute(&RUNNER, request(json!({})), arrived)
            .await
            .expect_err("the step never finishes");
        let case = format!("limit {limit:?}, lookup {lookup}s");
        assert_eq!(error.outcome(), "timed_out", "{case}");
        assert_eq!(arrived.elapsed().as_secs(), ends.as_secs(), "{case}");
        assert_released(&engine, &case);
    }
}

/// Dropping a call while its graph runs, as a disconnect does, releases its
/// reservation and capacity and records nothing.
///
/// # Panics
/// Panics when the call never reached its graph or anything stays held.
#[tokio::test(start_paused = true)]
async fn a_dropped_call_releases_everything() {
    let engine = hosted(MemoryResources::new(unfinished(None)));
    let call = engine.execute(&RUNNER, request(json!({})), Instant::now());
    tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect_err("the call is dropped mid-graph");
    assert_eq!(
        engine.resources.stages.lock().expect("stages").last(),
        Some(&"scope")
    );
    assert_released(&engine, "disconnect");
}

/// Assert the free queue and recording slots of `engine`.
///
/// # Panics
/// Panics when either count differs.
fn assert_free(engine: &MemoryEngine, queue: usize, recording: usize, case: &str) {
    assert_eq!(
        (
            engine.queue.slots.available_permits(),
            engine.recording.slots.available_permits(),
        ),
        (queue, recording),
        "{case}: free (queue, recording) slots"
    );
}

/// Queued work becomes runnable only through the acknowledgement of its own
/// input: a later input's acknowledgement admits that execution alone, a lost
/// input admits nothing, and each releases exactly the capacity it held.
///
/// # Panics
/// Panics when work is runnable early, under another tenant or twice, or
/// capacity is lost.
#[test]
fn only_its_own_durable_input_makes_work_runnable() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let runnable = || engine.queue.runnable();
    let (first, second) = (DataTenantId::new_v7(), DataTenantId::new_v7());
    for (tenant, work) in [(first, "held"), (second, "acknowledged")] {
        let capacity = engine.reserve_submission().expect("capacity is free");
        engine.submit(capacity, tenant, work, work);
    }
    assert_free(&engine, 0, 0, "staged inputs hold their capacity");
    assert_eq!(runnable(), [], "nothing runs before its input is durable");

    engine.recording.acknowledge("acknowledged");
    assert_eq!(runnable(), [(second, "acknowledged")]);
    assert_free(&engine, 1, 1, "the held input keeps its capacity");

    drop(engine.recording.take("held"));
    assert_eq!(runnable(), [(second, "acknowledged")], "lost input");
    assert_free(&engine, 2, 2, "a lost input releases its capacity");
}

/// A submission is reserved whole or not at all, before anything is staged:
/// either full side refuses without keeping the other's slot, and a producer
/// that finds no work releases both.
///
/// # Panics
/// Panics when a refusal differs or leaves capacity held or input staged.
#[test]
fn a_refused_submission_holds_nothing() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    for (slots, owner, free) in [
        (&engine.queue.slots, "queue", (0, 2)),
        (&engine.recording.slots, "recording", (2, 0)),
    ] {
        let taken = Arc::clone(slots)
            .try_acquire_many_owned(SLOTS)
            .expect("the slots are free");
        let refusal = engine
            .reserve_submission()
            .err()
            .expect("the full side refuses");
        assert_eq!(refusal.code(), "WYRD_VERIFICATION_429_STAGING_FULL");
        assert!(refusal.to_string().contains(owner), "{refusal}");
        assert_free(&engine, free.0, free.1, owner);
        drop(taken);
    }

    let unused = engine.reserve_submission().expect("capacity is free");
    assert_free(&engine, 1, 1, "reserved");
    drop(unused);
    assert_free(&engine, 2, 2, "unused");
    assert!(engine.recording.staged.lock().expect("staged").is_empty());
}
