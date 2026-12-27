//! The process engine over an in-memory host: real graph runs, stored
//! records, acknowledged queue admission and bounded capacity, with no server.

use std::collections::{BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use vala_verify_history::{Extent, FRAME_BYTES, Frame, History, Pointer};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::card::verifier::{Action, Check, Step};
use wyrd_spec::ids::{CardUid, VerificationResultId};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::state::{ExecutionIdentity, TerminalSelection};

use super::*;
use crate::progress::read_history;
use crate::{Append, HistoryFrames, HistoryLease, Observed, Selection, StateError};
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

/// One staged revision zero, holding its record slot until every frame is
/// acknowledged or the submission is lost.
pub(crate) struct StagedHistory {
    /// The frames storage was given.
    pub(crate) frames: Vec<Frame<'static>>,
    /// Told each frame's identity once it is durable.
    pub(crate) acknowledged: Box<dyn FnMut(uuid::Uuid) + Send>,
    /// The input's record slot.
    _slot: OwnedSemaphorePermit,
}

/// Stored histories. Storage keeps every durable copy it is given and judges
/// none of them.
pub(crate) struct MemoryHistory {
    /// The process ledger.
    pub(crate) ledger: ByteLedger,
    /// Staged inputs not yet durable, oldest first.
    pub(crate) staged: Mutex<Vec<StagedHistory>>,
    /// Every attempt to append a revision, durable once accepted.
    pub(crate) appends: MemoryWrites<Vec<Frame<'static>>>,
    /// How many of the next durable appends lose the acknowledgement of
    /// their last frame.
    pub(crate) lost_replies: AtomicUsize,
    /// Every durable frame, in the order it became so.
    pub(crate) frames: Mutex<Vec<Frame<'static>>>,
    /// Durable frames a read does not return yet.
    pub(crate) hidden: Mutex<BTreeSet<uuid::Uuid>>,
    /// Whether a read fails after returning its last frame.
    pub(crate) interrupted: AtomicBool,
    /// Held while a claim's read is answered; a test takes every permit to
    /// leave reads waiting.
    pub(crate) answering: Semaphore,
}

impl Default for MemoryHistory {
    /// Empty storage without a memory limit.
    fn default() -> Self {
        Self {
            ledger: ByteLedger::new(u64::MAX),
            staged: Mutex::default(),
            appends: MemoryWrites::default(),
            lost_replies: AtomicUsize::new(0),
            frames: Mutex::default(),
            hidden: Mutex::default(),
            interrupted: AtomicBool::new(false),
            answering: Semaphore::new(Semaphore::MAX_PERMITS),
        }
    }
}

impl MemoryHistory {
    /// Every visible frame by descending revision, each revision's frames
    /// from the last to the first, whatever execution or candidate it is of.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    pub(crate) fn read(&self) -> MemoryFrames {
        let hidden = self.hidden.lock().expect("hidden frames");
        let mut frames = self.frames.lock().expect("frames").clone();
        frames.retain(|frame| !hidden.contains(&frame.id()));
        frames
            .sort_by_key(|frame| std::cmp::Reverse((frame.header.pointer.revision, frame.ordinal)));
        MemoryFrames {
            frames: frames.into(),
            interrupted: self.interrupted.load(Ordering::SeqCst),
        }
    }

    /// Hide every durable frame `hides` picks, and show every other.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    pub(crate) fn hide(&self, hides: impl Fn(&Frame<'static>) -> bool) {
        let frames = self.frames.lock().expect("frames");
        *self.hidden.lock().expect("hidden frames") = frames
            .iter()
            .filter(|frame| hides(frame))
            .map(Frame::id)
            .collect();
    }

    /// What an inspection of `key` at `selected` reads, through the read
    /// recovery uses.
    ///
    /// # Errors
    /// Returns why the history cannot be used.
    ///
    /// # Panics
    /// Panics when the storage is poisoned, or its read waits.
    pub(crate) fn inspect(
        &self,
        key: HistoryKey,
        selected: Pointer,
    ) -> Result<History, StateError> {
        let read = pin!(read_history(self.read(), &self.ledger, key, selected));
        match read.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(history) => history,
            Poll::Pending => panic!("stored frames are read at once"),
        }
    }

    /// Make the oldest staged input durable and acknowledge its frames.
    ///
    /// # Panics
    /// Panics when none is staged or the storage is poisoned.
    pub(crate) fn acknowledge(&self) {
        let mut staged = self.staged.lock().expect("staged inputs").remove(0);
        for frame in staged.frames {
            let id = frame.id();
            self.frames.lock().expect("frames").push(frame);
            (staged.acknowledged)(id);
        }
    }
}

/// One read of stored frames.
pub(crate) struct MemoryFrames {
    /// What it has yet to return.
    frames: VecDeque<Frame<'static>>,
    /// Whether it fails once it returned everything.
    interrupted: bool,
}

impl HistoryFrames for MemoryFrames {
    /// The next frame, or the interruption after the last one.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] at the end of an interrupted read.
    fn next(&mut self) -> impl Future<Output = Result<Option<Frame<'static>>, StateError>> {
        std::future::ready(match self.frames.pop_front() {
            None if self.interrupted => Err(StateError::Unavailable("interrupted".to_owned())),
            next => Ok(next),
        })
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
    /// Stored incremental histories.
    pub(crate) history: Arc<MemoryHistory>,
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
            history: Arc::default(),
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

impl HistoryRecording for MemoryRecording {
    type Frames = MemoryFrames;

    /// The storage's ledger.
    fn ledger(&self) -> &ByteLedger {
        &self.history.ledger
    }

    /// Hold `input` until the test acknowledges or loses it.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    fn stage_history(
        &self,
        slot: OwnedSemaphorePermit,
        input: Candidate,
        acknowledged: impl FnMut(uuid::Uuid) + Send + 'static,
    ) {
        let mut staged = self.history.staged.lock().expect("staged inputs");
        staged.push(StagedHistory {
            frames: input.frames().map(Frame::into_owned).collect(),
            acknowledged: Box::new(acknowledged),
            _slot: slot,
        });
    }

    /// Keep another copy of every frame once the test releases it, and
    /// acknowledge them unless the reply is lost.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    async fn append(&self, _slot: &OwnedSemaphorePermit, candidate: &Candidate) -> Append {
        let history = &self.history;
        let frames: Vec<_> = candidate.frames().map(Frame::into_owned).collect();
        if !history.appends.write(frames.clone()).await {
            return Append::Refused;
        }
        let mut acknowledged: Vec<_> = frames.iter().map(Frame::id).collect();
        history.frames.lock().expect("frames").extend(frames);
        let lost = history
            .lost_replies
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        if lost.is_ok() {
            acknowledged.pop();
        }
        Append::Acknowledged(acknowledged)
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
pub(crate) const LEASE: Duration = Duration::from_secs(10);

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
    /// The selected end of its history; `None` for an execution recorded in
    /// whole checkpoints.
    selected: Option<Pointer>,
    /// Whether it was cancelled, which ends it for good.
    cancelled: bool,
}

impl Queued {
    /// The runnable execution `execution_id`, admitted now.
    fn new(
        execution_id: ExecutionId,
        tenant: DataTenantId,
        admission: &'static str,
        selected: Option<Pointer>,
    ) -> Self {
        Self {
            execution_id,
            tenant,
            admission,
            admitted: Instant::now(),
            attempts: 0,
            leased: false,
            token: None,
            expires: Instant::now(),
            selected,
            cancelled: false,
        }
    }

    /// Whether `token` holds this execution under an unexpired lease.
    fn held_by(&self, token: uuid::Uuid) -> bool {
        self.token == Some(token) && self.expires > Instant::now()
    }
}

/// What becomes of one selection sent to the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// It is applied when it may be, and answered.
    Answered,
    /// It never reaches the queue, and the caller learns nothing.
    LostRequest,
    /// It is applied, and the caller never learns so.
    LostReply,
    /// It reaches the queue only after this long, and is then answered.
    Delayed(Duration),
    /// It never reaches the queue, and the caller waits for good.
    Stalls,
    /// It is applied, and the caller waits for good.
    AppliedThenStalls,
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
    /// Every selection that was applied, in order.
    advances: Vec<Selection>,
    /// Every selection that reached the queue and was not applied, in order.
    refused: Vec<Selection>,
    /// What becomes of the next selections, in order; later ones are answered.
    deliveries: VecDeque<Delivery>,
    /// How many of the next observations of a row fail.
    unobservable: usize,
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
#[derive(Clone)]
pub(crate) struct MemoryLease {
    /// The queue's executions.
    executions: Arc<Mutex<Executions>>,
    /// The claim's token.
    token: uuid::Uuid,
    /// The claimed execution.
    execution_id: ExecutionId,
}

impl MemoryLease {
    /// The claim's secret.
    pub(crate) const fn token(&self) -> uuid::Uuid {
        self.token
    }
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
        let queued = executions.queued.iter_mut().find(|queued| {
            !queued.cancelled && (queued.token.is_none() || queued.expires <= now)
        })?;
        queued.token = Some(token);
        queued.expires = now + LEASE;
        queued.attempts += 1;
        let claimed = queued.clone();
        queued.leased = true;
        let lease = MemoryLease {
            executions: Arc::clone(&self.executions),
            token,
            execution_id: claimed.execution_id,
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

    /// Every selection that was applied, in order.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn advances(&self) -> Vec<Selection> {
        self.executions.lock().expect("queue").advances.clone()
    }

    /// Every selection that reached the queue and was not applied, in order.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn refused(&self) -> Vec<Selection> {
        self.executions.lock().expect("queue").refused.clone()
    }

    /// The pair the row of `key` holds.
    ///
    /// # Panics
    /// Panics when it holds none or the queue is poisoned.
    pub(crate) fn selected(&self, key: HistoryKey) -> Pointer {
        let executions = self.executions.lock().expect("queue");
        let row = executions
            .queued
            .iter()
            .find(|queued| queued.execution_id == key.execution);
        row.and_then(|queued| queued.selected)
            .expect("a selected revision")
    }

    /// Fail the next `count` observations of a row.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn unobservable(&self, count: usize) {
        self.executions.lock().expect("queue").unobservable = count;
    }

    /// Expire the lease of `key`, so it is runnable again.
    ///
    /// # Panics
    /// Panics when it has ended or the queue is poisoned.
    pub(crate) fn expire_one(&self, key: HistoryKey) {
        self.change(key, |queued| queued.token = None);
    }

    /// Cancel the execution `key`, taking its lease from any claim.
    ///
    /// # Panics
    /// Panics when it has ended or the queue is poisoned.
    fn cancel(&self, key: HistoryKey) {
        self.change(key, |queued| {
            queued.token = None;
            queued.cancelled = true;
        });
    }

    /// Make the row of `key` hold `selected`, which no writer of it did.
    ///
    /// # Panics
    /// Panics when it has ended or the queue is poisoned.
    pub(crate) fn replace_selected(&self, key: HistoryKey, selected: Pointer) {
        self.change(key, |queued| queued.selected = Some(selected));
    }

    /// Apply `change` to the row of `key`.
    ///
    /// # Panics
    /// Panics when it has ended or the queue is poisoned.
    fn change(&self, key: HistoryKey, change: impl FnOnce(&mut Queued)) {
        let mut executions = self.executions.lock().expect("queue");
        let row = executions
            .queued
            .iter_mut()
            .find(|queued| queued.execution_id == key.execution);
        change(row.expect("a queued execution"));
    }

    /// Remove the row of `key`.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn remove(&self, key: HistoryKey) {
        let mut executions = self.executions.lock().expect("queue");
        executions
            .queued
            .retain(|queued| queued.execution_id != key.execution);
    }

    /// Let `deliveries` become of the next selections.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn deliver_next(&self, deliveries: impl IntoIterator<Item = Delivery>) {
        let mut executions = self.executions.lock().expect("queue");
        executions.deliveries.extend(deliveries);
    }

    /// Whether every arranged [`Delivery`] was used.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    pub(crate) fn delivered(&self) -> bool {
        self.executions.lock().expect("queue").deliveries.is_empty()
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
        let queued = Queued::new(ExecutionId::new_v7(), tenant, admission, None);
        executions.lock().expect("queue").queued.push(queued);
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

impl HistoryQueue for MemoryQueue {
    /// Make the execution `key` runnable from `input` and free its slot.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn activate(
        (_slot, executions): Self::Reservation,
        key: HistoryKey,
        input: Pointer,
        admission: &'static str,
    ) {
        let queued = Queued::new(key.execution, key.tenant, admission, Some(input));
        executions.lock().expect("queue").queued.push(queued);
    }
}

impl HistoryLease for MemoryLease {
    type Error = &'static str;

    /// Apply `selection` to the row this lease holds unexpired when the row
    /// holds exactly the previous pair, unless its [`Delivery`] differs.
    ///
    /// # Errors
    /// Returns a failure when the request or its reply was lost.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    async fn select(&self, selection: &Selection) -> Result<bool, &'static str> {
        let delivery = {
            let mut executions = self.executions.lock().expect("queue");
            executions.deliveries.pop_front()
        };
        if let Some(Delivery::Delayed(transit)) = delivery {
            tokio::time::sleep(transit).await;
        }
        let applied = {
            let mut executions = self.executions.lock().expect("queue");
            let reached = !matches!(delivery, Some(Delivery::LostRequest | Delivery::Stalls));
            let key = selection.key();
            let applied = reached
                && executions
                    .queued
                    .iter_mut()
                    .find(|queued| {
                        queued.held_by(self.token)
                            && (queued.tenant, queued.execution_id) == (key.tenant, key.execution)
                            && queued.selected == Some(selection.previous())
                    })
                    .is_some_and(|queued| {
                        queued.selected = Some(selection.next());
                        true
                    });
            if applied {
                executions.advances.push(*selection);
            } else if reached {
                executions.refused.push(*selection);
            }
            applied
        };
        match delivery {
            None | Some(Delivery::Answered | Delivery::Delayed(_)) => Ok(applied),
            Some(Delivery::LostRequest | Delivery::LostReply) => Err("the connection was lost"),
            Some(Delivery::Stalls | Delivery::AppliedThenStalls) => std::future::pending().await,
        }
    }

    /// The claimed execution's row, whoever holds it now.
    ///
    /// # Errors
    /// Returns a failure while arranged ones remain.
    ///
    /// # Panics
    /// Panics when the queue is poisoned.
    fn observe(&self) -> impl Future<Output = Result<Option<Observed>, &'static str>> {
        let mut executions = self.executions.lock().expect("queue");
        if executions.unobservable > 0 {
            executions.unobservable -= 1;
            return std::future::ready(Err("the queue is unavailable"));
        }
        let row = executions
            .queued
            .iter()
            .find(|queued| queued.execution_id == self.execution_id);
        std::future::ready(Ok(row.and_then(|queued| {
            Some(Observed {
                owned: queued.held_by(self.token),
                selected: queued.selected?,
            })
        })))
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

/// An execution recorded as a history becomes runnable only once every frame
/// of its input is acknowledged, exactly once, with exactly that input
/// selected; an input lost with one frame outstanding activates nothing and
/// releases its capacity.
///
/// # Panics
/// Panics when a partly durable input is runnable, another pair is selected,
/// or capacity is lost.
#[test]
fn only_a_wholly_durable_input_is_selected() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let input = Admission {
        identity: ExecutionIdentity {
            verifier: target.verifier,
            subject: target.subject,
            deployment_environment: None,
            group_id: None,
            owner_card_uid: None,
        },
        inputs: serde_json::from_value(json!({
            "answer": { "kind": "json", "value": "x".repeat(600_000) },
        }))
        .expect("the input decodes"),
    };
    for lost in [true, false] {
        let key = HistoryKey {
            tenant: DataTenantId::new_v7(),
            execution: ExecutionId::new_v7(),
        };
        let capacity = engine.reserve_submission().expect("capacity is free");
        engine
            .submit_history(capacity, key, &target.spec, &input, "history")
            .expect("the input is staged");
        let history = &engine.recording.history;
        let mut staged = history.staged.lock().expect("staged").remove(0);
        let [first, second, last] = [0, 1, 2].map(|at: usize| staged.frames[at].id());
        for frame in [last, first, first] {
            (staged.acknowledged)(frame);
        }
        assert_eq!(engine.queue.runnable(), [], "a frame is not durable");
        if lost {
            drop(staged);
            assert_eq!(engine.queue.runnable(), [], "a lost input");
            assert_free(&engine, 2, 2, "a lost input releases its capacity");
            continue;
        }
        for frame in [second, second] {
            (staged.acknowledged)(frame);
        }
        assert_eq!(engine.queue.runnable(), [(key.tenant, "history")]);
        assert_eq!(engine.queue.selected(key), staged.frames[0].header.pointer);
        assert_eq!(engine.queue.selected(key).revision, 0);
    }
}

/// A Verifier that cannot complete over its input within what an execution
/// records is refused before anything is staged: its input alone leaves too
/// little, or its steps and checks certainly make more invocations than fit,
/// down to the last fact and however their paths rejoin. The items a fanout
/// freezes before its first member are one more fact and are stored once
/// more, in frames of their own. A step or check that reads a field of its
/// item counts only where every value is there. Work that might never run is
/// not held against it. Agents beyond the Agent budget count as the cheapest
/// that could spend it, beside the items their fanout freezes regardless,
/// also after an Agent the budget may stop, unless it reads that one's output.
///
/// # Panics
/// Panics when impossible work is staged, possible work is refused, or a
/// refusal keeps capacity.
#[test]
fn work_that_can_never_fit_is_refused() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let input = |answer: Value| Admission {
        identity: ExecutionIdentity {
            verifier: target.verifier.clone(),
            subject: target.subject.clone(),
            deployment_environment: None,
            group_id: None,
            owner_card_uid: None,
        },
        inputs: serde_json::from_value(json!({
            "answer": { "kind": "json", "value": answer },
        }))
        .expect("the input decodes"),
    };
    let fanout = |count: u32, more: Value| {
        let mut step = json!({
            "id": "each", "foreach": { "count": count },
            "action": { "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } }
        });
        let fields = step.as_object_mut().expect("a step");
        fields.extend(more.as_object().expect("fields").clone());
        let spec = json!({
            "inputs": { "answer": { "type": "json" } }, "steps": [step], "requirements": []
        });
        serde_json::from_value::<VerifierSpec>(spec).expect("a spec")
    };
    let when = json!({
        "when": { "path": "inputs.answer", "operator": "equals", "expected": "x" }
    });
    let whole = |count: u32, requirements: Value| {
        let mut spec = fanout(count, json!({}));
        spec.requirements = serde_json::from_value(requirements).expect("requirements");
        spec
    };
    let checks = json!([{
        "id": "answered", "statement": "There is an answer.",
        "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "x" }
    }]);
    // Two steps after the first join in twenty more pairs, each after both of
    // the last, so naming every path to the end would never finish.
    let diamond = |count: u32| {
        let code =
            json!({ "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } });
        let none = json!({ "items": "inputs.answer", "max_items": 1 });
        let mut steps = vec![json!({ "id": "s0", "foreach": { "count": count }, "action": code })];
        for side in ["a", "b"] {
            steps.push(json!({ "id": format!("{side}0"), "depends_on": ["s0"],
                "foreach": { "count": count }, "action": code }));
        }
        for at in 1..=20 {
            let after = ["a", "b"].map(|side| format!("{side}{}", at - 1));
            for side in ["a", "b"] {
                steps.push(json!({ "id": format!("{side}{at}"), "depends_on": after,
                    "foreach": none, "action": code }));
            }
        }
        let spec = json!({
            "inputs": { "answer": { "type": "json" } }, "steps": steps, "requirements": []
        });
        serde_json::from_value::<VerifierSpec>(spec).expect("a spec")
    };
    let over = |items: &str| {
        let items = json!({ "items": items, "max_items": 100_000 });
        fanout(0, json!({ "foreach": items }))
    };
    let (every, nested) = (over("inputs.answer"), over("inputs.answer[1]"));
    let ordinary = usize::try_from(Extent::ORDINARY.bytes).expect("addressable");
    let text = |length: usize| json!("x".repeat(length));
    let members = |count: usize| json!(vec![0; count]);
    // One item takes its bytes in the input and again once frozen, each in as
    // many frames; what else is recorded beside them is less than `beside`.
    let header = Extent::fact(0).bytes - size_of::<u64>() as u64;
    let copy = Extent::ORDINARY.bytes / 2;
    let headers = 2 * header * copy.div_ceil(FRAME_BYTES as u64);
    let headers = usize::try_from(headers).expect("addressable");
    let beside = 2 * 1024;
    let item = |stored: usize| json!([text(stored / 2)]);
    let titled = |with: usize, without: usize| {
        let mut items = vec![json!({ "title": 0 }); with];
        items.extend(vec![json!({}); without]);
        json!(items)
    };
    let reads = json!({ "kind": "code", "entrypoint": "f",
        "source": { "inline": "def f(): ..." }, "inputs": { "title": "item.title" } });
    let items = json!({ "items": "inputs.answer", "max_items": 100_000 });
    let read = fanout(0, json!({ "foreach": items, "action": reads }));
    let judged = fanout(
        0,
        json!({ "foreach": items, "requirements": [{
            "id": "titled", "statement": "It has a title.",
            "check": { "kind": "assert", "path": "item.title", "operator": "equals", "expected": 0 }
        }] }),
    );
    let agent = json!({ "kind": "agent", "agent": {
        "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
        "prompt": { "provider": "openai", "model": "gpt-4o", "response_format": "verdict",
            "messages": [{ "role": "user", "content": "Weigh it." }] }
    } });
    let budgeted = |budget: u32, mut spec: VerifierSpec| {
        let limits = json!({ "max_agent_invocations": budget });
        spec.limits = serde_json::from_value(limits).expect("limits");
        spec
    };
    let counted = |budget| budgeted(budget, fanout(25_001, json!({ "action": agent })));
    let frozen = |budget| {
        let fields = json!({ "foreach": items, "action": agent });
        budgeted(budget, fanout(0, fields))
    };
    // The same after `count` members of another Agent step, reading `reads`.
    let after = |budget, count: u32, reads: Value| {
        let mut spec = frozen(budget);
        let mut each = serde_json::to_value(&spec.steps[0]).expect("a step");
        each["depends_on"] = json!(["first"]);
        let action = each["action"].as_object_mut().expect("an action");
        action.extend(reads.as_object().expect("fields").clone());
        let first = json!({ "id": "first", "foreach": { "count": count }, "action": agent,
            "requirements": [{ "id": "sound", "statement": "It is sound.", "check": agent }] });
        spec.steps = serde_json::from_value(json!([first, each])).expect("steps");
        spec
    };
    let ordered = |budget| {
        let mut spec = after(budget, 1, json!({}));
        spec.steps[0].foreach = None;
        spec.steps[0].requirements.clear();
        spec
    };
    let mut weighing = agent["agent"].clone();
    weighing["prompt"]["messages"][0]["content"] = json!("Weigh ${it}.");
    let reads = |reference: &str| json!({ "agent": weighing, "inputs": { "it": reference } });
    let reading = |budget, reference: &str| after(budget, 30_000, reads(reference));
    // The budget stops the check of the one step this reads.
    let single = |reference: &str| {
        let mut spec = after(1, 1, reads(reference));
        spec.steps[0].foreach = None;
        spec
    };
    let mut listing = agent["agent"].clone();
    listing["tool_names"] = json!(["fs.read"]);
    let collected =
        json!({ "agent": listing, "workspace": { "/inputs/all": "steps.first.publications" } });
    let mut skippable = fanout(25_000, json!({ "depends_on": ["first"] }));
    let mut first = fanout(1, when.clone()).steps.remove(0);
    first.id = TaskId::new("first").expect("task id");
    skippable.steps.push(first);
    // The fanout now reads a step that repeats until the skippable one answers.
    let mut unsettled = skippable.clone();
    let mut again = serde_json::to_value(&fanout(1, json!({})).steps[0]).expect("a step");
    again["id"] = json!("again");
    again["repeat"] = json!({ "max_iterations": 2,
        "until": { "path": "steps.first.output", "operator": "equals", "expected": 0 } });
    unsettled
        .steps
        .push(serde_json::from_value(again).expect("a step"));
    let each = json!({ "id": "each", "foreach": { "count": 25_000 }, "action": {
        "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." },
        "inputs": { "it": "steps.again.output" } } });
    unsettled.steps[0] = serde_json::from_value(each).expect("a step");
    // Nothing can fail the same step without a member.
    let mut vacant = unsettled.clone();
    for step in &mut vacant.steps {
        if step.id.as_str() == "again" {
            step.foreach = serde_json::from_value(items.clone()).expect("a fanout");
        }
    }
    // Agents that repeat until the skippable step answers.
    let repeated = |budget| {
        let again = json!({ "action": agent, "repeat": { "max_iterations": 2,
            "until": { "path": "steps.first.output", "operator": "equals", "expected": 0 } } });
        let mut spec = fanout(25_001, again);
        spec.steps.push(skippable.steps[1].clone());
        budgeted(budget, spec)
    };
    // Every member of the last fanout reads a step that repeats until `path`
    // equals `expected`, after a fanout of `count` or, for none, of the input.
    let until = |count: u32, path: &str, expected: Value| {
        let mut spec = unsettled.clone();
        for step in &mut spec.steps {
            if step.id.as_str() == "first" {
                step.when = None;
                let counted = json!({ "count": count });
                let foreach = if count == 0 { &items } else { &counted };
                step.foreach = serde_json::from_value(foreach.clone()).expect("a fanout");
            } else if let Some(repeat) = &mut step.repeat {
                let read = json!({ "path": path, "operator": "equals", "expected": expected });
                repeat.until = serde_json::from_value(read).expect("a condition");
            }
        }
        spec
    };
    // The step that repeats is itself a fanout over `foreach`, with a check.
    let across = |foreach: Value, path: &str, expected: Value| {
        let mut spec = until(1, path, expected);
        let again = spec.steps.iter_mut().find(|step| step.repeat.is_some());
        let again = again.expect("a repeat");
        again.foreach = serde_json::from_value(foreach).expect("a fanout");
        again.requirements = serde_json::from_value(checks.clone()).expect("requirements");
        spec
    };
    let verdict = |expected: &str| {
        let path = "steps.again.requirements.answered.outcome";
        across(json!({ "count": 1 }), path, json!(expected))
    };
    // Every member of the last fanout reads one Agent step with `fields`, beside
    // another that may be skipped.
    let spending = |budget, fields: Value| {
        let mut spec = unsettled.clone();
        let mut again = json!({ "id": "again", "action": agent });
        let step = again.as_object_mut().expect("a step");
        step.extend(fields.as_object().expect("fields").clone());
        let again: Step = serde_json::from_value(again).expect("a step");
        spec.steps.retain(|step| step.id != again.id);
        spec.steps.push(again);
        budgeted(budget, spec)
    };
    let ends = |path: &str, expected: Value| {
        json!({ "repeat": { "max_iterations": 2, "until": {
            "path": path, "operator": "equals", "expected": expected } } })
    };
    let index = |expected: u32| ends("iteration.index", json!(expected));
    let first = || ends("item_index", json!(0));
    let twice = |budget, repeat: Value| {
        let mut spec = fanout(12_501, repeat);
        spec.steps[0].action = serde_json::from_value(agent.clone()).expect("an action");
        budgeted(budget, spec)
    };
    let checked = |count: u32| {
        let mut spec = fanout(count, index(1));
        spec.steps[0].requirements = serde_json::from_value(checks.clone()).expect("requirements");
        spec
    };
    // Items of which `once` stop at the first iteration, and the rest at the
    // last; then those with a field, which a check of every iteration reads.
    let mut mixed = every.clone();
    let repeat = ends("item", json!(0))["repeat"].clone();
    mixed.steps[0].repeat = serde_json::from_value(repeat).expect("a repeat");
    let ones = |once: usize, more: usize| json!([vec![0; once], vec![1; more]].concat());
    let mut partly = judged.clone();
    let repeat = first()["repeat"].clone();
    partly.steps[0].repeat = serde_json::from_value(repeat).expect("a repeat");
    let contested = |budget| {
        let mut spec = spending(budget, json!({}));
        let first = spec.steps.iter_mut().find(|step| step.when.is_some());
        first.expect("a condition").action =
            serde_json::from_value(agent.clone()).expect("an action");
        spec
    };
    // Beside the one Agent step, a repeat over the input has an Agent check of
    // `reference`.
    let weighed = |budget, reference: &str| {
        let mut spec = spending(budget, json!({}));
        let mut step = partly.steps[0].clone();
        step.id = TaskId::new("weighed").expect("task id");
        let mut check = reads(reference);
        check["kind"] = json!("agent");
        let sound = json!([{ "id": "sound", "statement": "It is sound.", "check": check }]);
        step.requirements = serde_json::from_value(sound).expect("requirements");
        spec.steps.push(step);
        spec
    };
    // One long item among `count`, which leaves `free` bytes once frozen.
    let long = |free: usize, count: usize| {
        let mut items = vec![json!(0); count - 1];
        items.push(text((ordinary - headers - free) / 2));
        json!(items)
    };
    // Every certain Agent check repeats a long statement. A second step, which
    // may be skipped, has Agents that could spend the budget for less.
    let costly = |other: &Value| {
        let mut spec = fanout(
            30,
            json!({ "requirements": [{
                "id": "judged", "statement": "x".repeat(1 << 20), "check": agent
            }] }),
        );
        let step = json!({ "id": "other", "foreach": { "count": 30 },
            "when": when["when"], "action": other });
        spec.steps
            .push(serde_json::from_value(step).expect("a step"));
        budgeted(20, spec)
    };
    let code = json!({ "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } });
    for (case, spec, answer, fits) in [
        ("a small input", &*target.spec, text(1), true),
        ("a filling input", &*target.spec, text(ordinary), false),
        (
            "a fanout that fits",
            &fanout(24_000, json!({})),
            text(1),
            true,
        ),
        (
            "a fanout too wide",
            &fanout(25_000, json!({})),
            text(1),
            false,
        ),
        (
            "exactly every fact",
            &whole(24_999, json!([])),
            text(1),
            true,
        ),
        (
            "one check too many",
            &whole(24_999, checks.clone()),
            text(1),
            false,
        ),
        ("items for every fact", &every, members(24_998), true),
        ("one item too many", &every, members(24_999), false),
        (
            "nested items that fit",
            &nested,
            json!([0, members(24_998)]),
            true,
        ),
        (
            "a nested item too many",
            &nested,
            json!([0, members(24_999)]),
            false,
        ),
        (
            "an item stored twice",
            &every,
            item(ordinary - headers - beside),
            true,
        ),
        (
            "an item only its frames keep out",
            &every,
            item(ordinary - headers),
            false,
        ),
        ("a field of every item", &read, titled(24_998, 0), true),
        ("a field of one too many", &read, titled(24_999, 0), false),
        ("a field one item lacks", &read, titled(24_998, 1), true),
        ("a field no item has", &read, titled(0, 24_999), true),
        (
            "checks of the items with a field",
            &judged,
            titled(4_998, 15_002),
            true,
        ),
        (
            "one check of an item too many",
            &judged,
            titled(4_999, 15_001),
            false,
        ),
        ("a diamond that fits", &diamond(8_326), members(0), true),
        ("a diamond too wide", &diamond(8_327), members(0), false),
        (
            "one that may be skipped",
            &fanout(25_000, when.clone()),
            text(1),
            true,
        ),
        ("a budget for every fact", &counted(24_999), text(1), true),
        ("a budget past every fact", &counted(25_000), text(1), false),
        (
            "a budget beside frozen items",
            &frozen(24_998),
            members(25_001),
            true,
        ),
        (
            "a budget past frozen items",
            &frozen(24_999),
            members(25_001),
            false,
        ),
        (
            "a long item beside its budget",
            &frozen(1),
            long(8 * 1024, 2),
            true,
        ),
        (
            "a long item frozen on any budget",
            &frozen(1),
            long(0, 2),
            false,
        ),
        (
            "bytes for a small budget",
            &frozen(500),
            long(2 << 20, 10_000),
            true,
        ),
        (
            "bytes a larger budget spends",
            &frozen(9_000),
            long(2 << 20, 10_000),
            false,
        ),
        (
            "items frozen after an Agent",
            &ordered(24_998),
            members(25_001),
            true,
        ),
        (
            "items frozen after an Agent past every fact",
            &ordered(24_999),
            members(25_001),
            false,
        ),
        (
            "a long item after an Agent",
            &ordered(1),
            long(8 * 1024, 2),
            true,
        ),
        (
            "a long item frozen after an Agent",
            &ordered(1),
            long(0, 2),
            false,
        ),
        (
            "items never frozen without an output",
            &reading(24_999, "steps.first.output"),
            members(25_001),
            true,
        ),
        (
            "items frozen beside a status",
            &reading(24_999, "steps.first.status"),
            members(25_001),
            false,
        ),
        (
            "items frozen beside a verdict",
            &single("steps.first.requirements.sound.outcome"),
            long(0, 2),
            false,
        ),
        (
            "items frozen beside a collection",
            &after(24_999, 30_000, collected),
            members(25_001),
            false,
        ),
        (
            "a fanout after one that may be skipped",
            &skippable,
            text(1),
            false,
        ),
        (
            "a fanout reading one that may never settle on an answer",
            &unsettled,
            text(1),
            true,
        ),
        (
            "a fanout reading an empty one that repeats",
            &vacant,
            members(0),
            false,
        ),
        (
            "no items frozen without an output",
            &reading(24_998, "steps.first.output"),
            members(0),
            true,
        ),
        (
            "no items frozen past every fact",
            &reading(24_999, "steps.first.output"),
            members(0),
            false,
        ),
        (
            "first iterations for every fact",
            &repeated(24_999),
            text(1),
            true,
        ),
        (
            "first iterations past every fact",
            &repeated(25_000),
            text(1),
            false,
        ),
        (
            "an index an empty output lacks",
            &until(0, "steps.first.output[0]", json!(0)),
            members(0),
            true,
        ),
        (
            "an empty output that never matches",
            &until(0, "steps.first.output", json!([0])),
            members(0),
            true,
        ),
        (
            "an empty output that matches",
            &until(0, "steps.first.output", json!([])),
            members(0),
            false,
        ),
        (
            "an empty status that never matches",
            &until(0, "steps.first.status", json!("failed")),
            members(0),
            true,
        ),
        (
            "an empty status that matches",
            &until(0, "steps.first.status", json!("succeeded")),
            members(0),
            false,
        ),
        (
            "an output that is not empty",
            &until(1, "steps.first.output", json!([])),
            text(1),
            true,
        ),
        (
            "an output only the run knows",
            &until(1, "steps.first.output[0]", json!(0)),
            text(1),
            true,
        ),
        (
            "a status only the run knows",
            &until(1, "steps.first.status", json!("succeeded")),
            text(1),
            true,
        ),
        (
            "a verdict there is none of",
            &verdict("impossible"),
            text(1),
            true,
        ),
        (
            "a verdict only the run knows",
            &verdict("passed"),
            text(1),
            true,
        ),
        (
            "no previous output to compare",
            &until(1, "iteration.previous", Value::Null),
            text(1),
            true,
        ),
        (
            "an input that never matches",
            &until(1, "inputs.answer", json!("y")),
            text(1),
            true,
        ),
        (
            "an input that matches",
            &until(1, "inputs.answer", json!("x")),
            text(1),
            false,
        ),
        (
            "an iteration past the last",
            &until(1, "iteration.index", json!(2)),
            text(1),
            true,
        ),
        (
            "the last iteration",
            &until(1, "iteration.index", json!(1)),
            text(1),
            false,
        ),
        (
            "a member past the last",
            &until(1, "item_index", json!(1)),
            text(1),
            true,
        ),
        (
            "the only member",
            &until(1, "item_index", json!(0)),
            text(1),
            false,
        ),
        (
            "one member of two",
            &across(json!({ "count": 2 }), "item_index", json!(0)),
            text(1),
            true,
        ),
        (
            "one item of two",
            &across(items.clone(), "item", json!(0)),
            json!([0, 1]),
            true,
        ),
        (
            "every item",
            &across(items.clone(), "item", json!(0)),
            members(2),
            false,
        ),
        (
            "a budget short of the iteration it waits for",
            &spending(1, index(1)),
            text(1),
            true,
        ),
        (
            "a budget for the iteration it waits for",
            &spending(2, index(1)),
            text(1),
            false,
        ),
        (
            "a budget for the first iteration it stops at",
            &spending(1, index(0)),
            text(1),
            false,
        ),
        (
            "a budget short of a retry",
            &spending(1, json!({ "retries": 1 })),
            text(1),
            true,
        ),
        (
            "a budget another Agent may spend",
            &contested(1),
            text(1),
            true,
        ),
        ("a budget for both Agents", &contested(2), text(1), false),
        (
            "second iterations on a budget for every fact",
            &twice(24_999, index(1)),
            text(1),
            true,
        ),
        (
            "second iterations on a budget past every fact",
            &twice(25_000, index(1)),
            text(1),
            false,
        ),
        (
            "second iterations that fit",
            &fanout(12_499, index(1)),
            text(1),
            true,
        ),
        (
            "second iterations past every fact",
            &fanout(12_500, index(1)),
            text(1),
            false,
        ),
        (
            "checks of second iterations that fit",
            &checked(6_249),
            text(1),
            true,
        ),
        (
            "checks of second iterations past every fact",
            &checked(6_250),
            text(1),
            false,
        ),
        (
            "every iteration of one that never stops",
            &fanout(12_500, ends("inputs.answer", json!("y"))),
            text(1),
            false,
        ),
        (
            "one iteration of one that cannot be read",
            &fanout(12_500, ends("inputs.answer", json!(0))),
            text(1),
            true,
        ),
        (
            "one iteration of one that may stop",
            &fanout(12_500, ends("iteration.output", json!(0))),
            text(1),
            true,
        ),
        (
            "a second iteration of every member but one",
            &fanout(12_500, first()),
            text(1),
            true,
        ),
        (
            "a second iteration of one member too many",
            &fanout(12_501, first()),
            text(1),
            false,
        ),
        (
            "a budget beside the member that stops at once",
            &twice(24_999, first()),
            text(1),
            true,
        ),
        (
            "a budget past the member that stops at once",
            &twice(25_000, first()),
            text(1),
            false,
        ),
        (
            "a second iteration of some items",
            &mixed,
            ones(2, 12_498),
            true,
        ),
        (
            "a second iteration of one item too many",
            &mixed,
            ones(1, 12_499),
            false,
        ),
        (
            "checks of the iterations of items with a field",
            &partly,
            titled(2_500, 7_500),
            true,
        ),
        (
            "one item too many with checked iterations",
            &partly,
            titled(2_501, 7_499),
            false,
        ),
        (
            "a budget for the items a check can read",
            &weighed(2, "item.title"),
            titled(1, 1),
            false,
        ),
        (
            "a budget short of the items a check can read",
            &weighed(1, "item.title"),
            titled(1, 1),
            true,
        ),
        (
            "a budget short of every item a check can read",
            &weighed(2, "item.title"),
            titled(2, 0),
            true,
        ),
        (
            "a budget beside a check of nothing",
            &weighed(1, "inputs.answer[2]"),
            titled(1, 1),
            false,
        ),
        ("costly checks", &costly(&code), text(1), false),
        (
            "costly checks a cheaper step may spare",
            &costly(&agent),
            text(1),
            true,
        ),
    ] {
        let valid = spec.validate();
        assert!(valid.is_ok(), "{case}: {valid:?}");
        let key = HistoryKey {
            tenant: DataTenantId::new_v7(),
            execution: ExecutionId::new_v7(),
        };
        let capacity = engine.reserve_submission().expect("capacity is free");
        let submitted = engine.submit_history(capacity, key, spec, &input(answer), "history");
        let staged = || engine.recording.history.staged.lock().expect("staged");
        assert_eq!(submitted.is_ok(), fits, "{case}: {submitted:?}");
        assert_eq!(staged().len(), usize::from(fits), "{case}");
        if let Err(refusal) = submitted {
            assert_eq!(refusal.code(), "WYRD_VERIFICATION_413_INPUT_TOO_LARGE");
        }
        staged().clear();
        assert_free(&engine, 2, 2, case);
    }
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
