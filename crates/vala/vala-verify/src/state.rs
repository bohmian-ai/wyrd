//! The recoverable state of one running Verifier execution.
//!
//! [`RunState`] is the one owner of a queued execution's [`ExecutionState`]
//! while a claim runs it; direct executions have no recoverable state. Steps
//! validate and change the live state in memory under a short lock and return
//! at once: no step waits for a lease confirmation, recording capacity, or a
//! write. A background flush persists the state through the claim's
//! [`ClaimRecording`]: it freezes every change so far into the next
//! revision, one at a time, so changes made while a revision is in
//! flight coalesce into the one after it. The recording decides whether a
//! revision holds the complete state or only the changes since the last.
//!
//! One content is accepted for a revision and any other is refused, so a
//! writer resumed from an older revision than the accepted one is refused
//! instead of overwriting it. A refused revision, an unknown
//! acceptance, or a lost lease breaks the writer, whose next step then
//! fails. Live progress not yet accepted is lost with its process. Whatever
//! ends a claim awaits [`RunState::persisted`] off its computation.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use vala_verify_agent::{AgentSession, QueuedSession, SessionState};
use vala_verify_eval::{Checkpoints, EngineError, Growth, Retained, VerificationGraph};
use vala_verify_history::{Admission, Fact, HistoryError};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{
    ApprovalId, CardUid, EvidenceId, ExecutionId, SlotName, VerificationResultId,
};
use wyrd_spec::storage::StoredObjectRef;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, InputDeclaration, InputWait, InvocationSettlement, Producer, Publication,
    PublicationKind,
};
use wyrd_spec::verification::state::{
    AcceptedPublication, ApprovalOccurrence, ControlRecord, ExecutionIdentity, ExecutionState,
    ExecutionStateError, InvocationRecord, RecordedApproval, TerminalFailure, TerminalSelection,
};
use wyrd_spec::verification::{TaskId, VerificationError, VerificationExecutionStatus};

use crate::account::{Need, Reserved};
use crate::claim::exhausted;
use crate::progress::{Captured, ClaimRecording, Recovered};
use crate::{HistoryLease, HistoryRecording, SelectedProgress, VerificationRecording};

/// The server-issued id of `execution`'s approval `occurrence`: derived from
/// the step, fanout item, and repeat iteration, so distinct occurrences never
/// share an id and the same occurrence keeps its id across attempts.
///
/// # Panics
/// Never: the digest is stamped as a version 7 UUID before it is wrapped.
#[must_use]
pub fn approval_id(execution: ExecutionId, occurrence: &ApprovalOccurrence) -> ApprovalId {
    let index = |part: Option<u32>| {
        part.map_or([0; 5], |at| {
            let [a, b, c, d] = at.to_be_bytes();
            [1, a, b, c, d]
        })
    };
    let step = occurrence.step.as_str().as_bytes();
    let digest = Sha256::new()
        .chain_update(b"wyrd.verification.approval.v1")
        .chain_update(execution.as_uuid().as_bytes())
        .chain_update((step.len() as u64).to_be_bytes())
        .chain_update(step)
        .chain_update(index(occurrence.item))
        .chain_update(index(occurrence.iteration))
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    ApprovalId::new(uuid::Uuid::from_bytes(bytes))
        .expect("a version 7 shaped UUID is a valid approval id")
}

/// Why an execution's state cannot be used.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StateError {
    /// The host does not admit reading the state now. Recovery is retried.
    #[error("the host does not admit reading the execution state now")]
    Busy,
    /// The state cannot be read or written now: the host's
    /// lookup of the newest revision failed. Recovery is retried.
    #[error("the execution state is unavailable: {0}")]
    Unavailable(String),
    /// The accepted revision is in a format this worker does not run.
    #[error(transparent)]
    Incompatible(#[from] ExecutionStateError),
    /// The accepted history contradicts its own selection. Nothing runs until
    /// the original history is readable again.
    #[error("the execution state is corrupt: {0}")]
    Corrupt(String),
    /// The verified history was admitted for another Verifier or subject than
    /// the claim would run. Nothing runs until the claim names the admitted
    /// ones.
    #[error("the execution was admitted for another Verifier or subject than its claim names")]
    Mismatched,
    /// A revision was refused, could not be staged, or its acceptance is
    /// unknown; this writer releases nothing more.
    #[error("the execution state no longer accepts this writer's changes")]
    Stale,
}

impl From<HistoryError> for StateError {
    /// A history that is not wholly visible is unavailable, one that does
    /// not fit now is refused admission, and an unreadable format and a
    /// contradiction keep their own kind.
    fn from(error: HistoryError) -> Self {
        match error {
            HistoryError::Missing { .. } => Self::Unavailable(error.to_string()),
            HistoryError::Incompatible { found, .. } => {
                Self::Incompatible(ExecutionStateError::Incompatible {
                    found: found.into(),
                })
            }
            HistoryError::Pressure(_) => Self::Busy,
            HistoryError::Corrupt { .. } => Self::Corrupt(error.to_string()),
        }
    }
}

/// The one terminal decision an execution's state holds: a selected
/// outcome or a recorded failure, whichever was accepted first.
#[derive(Debug, PartialEq)]
pub enum Decision {
    /// The outcome the execution completes with.
    Selected(Retained<TerminalSelection>),
    /// How the execution ended without an outcome.
    Failed(TerminalFailure),
}

/// The execution identities every revision's row records.
#[derive(Debug, Clone)]
pub struct StateRow {
    /// The execution.
    pub execution_id: ExecutionId,
    /// The Verifier running it.
    pub verifier_uid: CardUid,
    /// The Card verified.
    pub card_uid: CardUid,
    /// The owner Service, when known.
    pub owner_card_uid: Option<CardUid>,
    /// The application Run judged, when there is one.
    pub run_id: Option<RunId>,
    /// The accepted deployment environment tag.
    pub deployment_environment: Option<String>,
    /// The execution's subject and actor, which the host stamps on each row.
    pub attribution: Attribution,
    /// The exact identity every revision records.
    pub identity: ExecutionIdentity,
}

/// One complete revision of an execution's state, frozen for its host to
/// store.
///
/// It owns everything the write needs, so preparing it holds no lock and
/// outlives the claim that froze it when the host cannot stop at once.
#[derive(Debug)]
pub struct CheckpointRecord {
    /// The execution's tenant.
    pub tenant: DataTenantId,
    /// The identities the revision's row records.
    pub row: Arc<StateRow>,
    /// The revision, one after the last accepted.
    pub revision: i64,
    /// The complete state, with the charge of its copied buffers, which is
    /// released when the host drops it.
    pub state: Retained<ExecutionState>,
}

/// The call that asks to accept one publication.
#[derive(Debug, Clone, Copy)]
pub struct PublicationCall<'a> {
    /// The publication to accept.
    pub publication: &'a Publication,
    /// The accepting call's identity, stable across its replays.
    pub call_id: &'a str,
    /// Digest of the call's canonical arguments.
    pub arguments: &'a Sha256Hex,
    /// The completed File descriptor of each manifest file, in manifest
    /// order; empty for a JSON publication.
    pub objects: &'a [StoredObjectRef],
    /// The bytes the publication retains: a JSON value's serialized length,
    /// or the sum of its manifest's file sizes.
    pub retained_bytes: u64,
}

/// The effective cumulative ceilings of one execution's publications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationBudget {
    /// Most publications the execution may accept across all attempts.
    pub max_count: u32,
    /// Most bytes its accepted publications may retain together.
    pub max_bytes: u64,
}

/// The cumulative ceiling a refused publication would cross.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationLimit {
    /// [`PublicationBudget::max_count`].
    Count,
    /// [`PublicationBudget::max_bytes`].
    Bytes,
}

/// Outcome of accepting one publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationAcceptance {
    /// The publication is part of the accepted state.
    Accepted,
    /// The same call with the same arguments already published it; the
    /// accepted kind is its receipt.
    Replayed(PublicationKind),
    /// Another call, or the same call with other arguments, holds the name
    /// in this attempt, or the same call already published another name or
    /// was accepted with other File descriptors.
    Conflict,
    /// Accepting it would cross a cumulative ceiling; nothing changed.
    OverBudget(PublicationLimit),
    /// The writer no longer holds the state, its lease, or its deadline;
    /// nothing changed.
    StaleLease,
}

/// The live state, and how much of it the host accepted from this writer.
struct Held<W: ClaimRecording> {
    /// The live state steps read and change.
    state: ExecutionState,
    /// What the changes no revision holds yet were, as the recording needs
    /// them.
    captured: W::Captured,
    /// The buffers `state` was recovered with.
    _recovered: Option<ByteCharge>,
    /// Hosted outputs retained by this claim's invocation settlements.
    action_memory: Option<ByteCharge>,
    /// Hosted outputs moved into the terminal selection.
    terminal_memory: Option<ByteCharge>,
    /// Changes applied to `state` since the claim; a change's ticket is this
    /// count once it is applied.
    changes: u64,
    /// Where the accepted revision ends.
    position: W::Position,
    /// The last change the accepted revision holds.
    covered: u64,
    /// Whether the background flush is running; at most one per writer, so
    /// at most one frozen revision of the execution exists at a time.
    writing: bool,
    /// Set once a revision was refused, its acceptance is unknown, or the
    /// writer's lease was lost; this writer records nothing more.
    broken: bool,
}

impl<W: ClaimRecording> Held<W> {
    /// `state`, accepted at `position` and holding `memory`, with nothing
    /// pending in `captured`.
    const fn new(
        state: ExecutionState,
        position: W::Position,
        memory: Option<ByteCharge>,
        captured: W::Captured,
    ) -> Self {
        Self {
            state,
            captured,
            _recovered: memory,
            action_memory: None,
            terminal_memory: None,
            changes: 0,
            position,
            covered: 0,
            writing: false,
            broken: false,
        }
    }

    /// Mandatory settlement cannot be refused after acceptance. Account
    /// for the copied buffers before cloning and release them with the copy.
    fn settlement_memory(&self, include_actions: bool) -> Option<ByteCharge> {
        let terminal = self.terminal_memory.as_ref();
        let actions = self.action_memory.as_ref().filter(|_| include_actions);
        let mut copy = terminal.or(actions)?.sibling();
        copy.grow_infallible(
            terminal.map_or(0, ByteCharge::bytes) + actions.map_or(0, ByteCharge::bytes),
        );
        Some(copy)
    }

    /// A copy of the live terminal decision, if one has been recorded.
    fn decision(&self) -> Option<Decision> {
        self.state
            .terminal
            .as_ref()
            .map(|selection| {
                let copied = self.captured.copied(selection);
                Decision::Selected(Retained {
                    memory: copied.or_else(|| self.settlement_memory(false)),
                    value: selection.clone(),
                })
            })
            .or_else(|| self.state.failure.clone().map(Decision::Failed))
    }
}

/// One writer's live state and its background persistence: everything a
/// revision is written with, shared with the flush that writes it.
struct Writer<W: ClaimRecording> {
    /// The host recording every revision is written through.
    recording: W,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The identities every revision's row records.
    row: Arc<StateRow>,
    /// The execution's lease-loss token, which ends its writes and fails its
    /// later changes.
    lost: CancellationToken,
    /// The live state and its acceptance, locked only to read or change
    /// memory, never across a host call.
    held: Mutex<Held<W>>,
    /// Notified whenever the flush accepts a revision, breaks, or stops.
    flushed: Notify,
    /// Notified whenever kept room is released, or none can be kept again:
    /// nothing more fits, or the writer broke.
    released: Notify,
}

impl<W: ClaimRecording> Writer<W> {
    /// The live state under its short lock.
    fn lock(&self) -> MutexGuard<'_, Held<W>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this writer may change the state: nothing broke it and its
    /// lease has not been lost.
    fn current(&self, held: &Held<W>) -> bool {
        !held.broken && !self.lost.is_cancelled()
    }

    /// Capture `fact`, which the caller applies next.
    ///
    /// # Errors
    /// Returns the reason when it does not fit what an execution records;
    /// whatever waits for room then ends too.
    fn capture(&self, captured: &mut W::Captured, fact: &Fact<'_>) -> Result<(), String> {
        if captured.capture(fact) {
            return Ok(());
        }
        self.released.notify_waiters();
        Err(exhausted().message)
    }

    /// Record one change applied to `held`'s state and start the background
    /// flush unless one is running.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime, where the flush cannot start.
    fn changed(self: &Arc<Self>, held: &mut Held<W>) {
        held.changes += 1;
        if !held.writing {
            held.writing = true;
            tokio::spawn(Arc::clone(self).flush());
        }
    }

    /// Persist every change in background until an accepted revision holds
    /// the latest one or the writer breaks.
    ///
    /// One revision is written at a time, so changes made while it is in
    /// flight coalesce into the one after it. A revision that is not
    /// accepted breaks the writer.
    async fn flush(self: Arc<Self>) {
        loop {
            {
                let mut held = self.lock();
                if held.broken || held.covered >= held.changes {
                    held.writing = false;
                    drop(held);
                    self.flushed.notify_waiters();
                    return;
                }
            }
            let accepted = self.write_next().await;
            {
                let mut held = self.lock();
                if let Some((position, covered)) = accepted {
                    held.position = position;
                    held.covered = covered;
                } else {
                    tracing::warn!(execution_id = %self.row.execution_id, after = ?held.position, lease_lost = self.lost.is_cancelled(), "the next execution state revision was not accepted; its writer stops");
                    held.broken = true;
                    self.released.notify_waiters();
                }
            }
            self.flushed.notify_waiters();
        }
    }

    /// Write the next revision and return where it ends with the last change
    /// it holds, or `None` when it was refused or the lease was lost first.
    ///
    /// Capacity is reserved before the revision is frozen, so it holds every
    /// change made while waiting for it. Only freezing takes the state's
    /// lock.
    async fn write_next(&self) -> Option<(W::Position, u64)> {
        let reservation = tokio::select! {
            biased;
            () = self.lost.cancelled() => return None,
            reservation = self.recording.reserve() => reservation,
        };
        let (covered, frozen) = {
            let mut held = self.lock();
            let captured = held.captured.take();
            let frozen =
                self.recording
                    .freeze(self.tenant, &self.row, held.position, captured, || {
                        Retained {
                            memory: held.settlement_memory(true),
                            value: held.state.clone(),
                        }
                    });
            (held.changes, frozen)
        };
        tokio::select! {
            biased;
            () = self.lost.cancelled() => None,
            position = self.recording.persist(reservation, frozen) => {
                position.map(|position| (position, covered))
            }
        }
    }
}

/// Room kept in one writer's history until dropped.
pub struct KeptRoom<W: ClaimRecording> {
    /// The writer keeping it.
    writer: Arc<Writer<W>>,
    /// Its id there.
    id: u64,
}

impl<W: ClaimRecording> Drop for KeptRoom<W> {
    /// Give back what was not used and wake whoever waits for room.
    fn drop(&mut self) {
        self.writer.lock().captured.release(self.id);
        self.writer.released.notify_waiters();
    }
}

/// The recoverable state of one running execution and its only writer.
///
/// Steps change the live state in memory and return at once; a background
/// flush persists it as revisions through the claim's recording `W`. Whatever
/// ends a claim awaits [`Self::persisted`] off its computation.
pub struct RunState<W: ClaimRecording> {
    /// The live state and its background persistence.
    writer: Arc<Writer<W>>,
    /// What the execution was admitted with, when its recording holds it.
    origin: Arc<W::Origin>,
    /// The instant this writer's attempt ends.
    deadline: tokio::time::Instant,
}

impl<W: VerificationRecording + 'static> RunState<W> {
    /// A writer of `tenant`'s execution state for one claim, resuming
    /// `accepted`, its newest accepted revision and state, and writing each
    /// later revision through `recording`.
    ///
    /// It records `row`'s identity unless the state already holds one. The
    /// claim's attempt ends at `deadline`, and `lost` is its lease-loss
    /// token. The live state is a small graph left to aggregate pressure;
    /// only retained outputs and written revisions are charged.
    pub fn new(
        recording: W,
        tenant: DataTenantId,
        row: StateRow,
        (position, state): (i64, ExecutionState),
        deadline: tokio::time::Instant,
        lost: CancellationToken,
    ) -> Self {
        let accepted = Recovered {
            position,
            state,
            origin: (),
            memory: None,
        };
        Self::resume(recording, tenant, row, accepted, deadline, lost)
    }
}

impl<W: HistoryRecording, L: HistoryLease> RunState<SelectedProgress<W, L>> {
    /// What the execution was admitted with, as its selected history pins it.
    #[must_use]
    pub fn admission(&self) -> &Admission {
        &self.origin
    }

    /// `engine` as [`Self::restore`] makes it, and what `copy` takes for its
    /// run of the admission the execution started from. `copy` is called only
    /// once the memory of a copy is charged.
    ///
    /// # Errors
    /// As [`Self::restore`]; `copy` is then never called.
    pub fn restore_admitted<T>(
        self: &Arc<Self>,
        engine: VerificationGraph,
        copy: impl FnOnce(&Admission) -> T,
    ) -> Result<(VerificationGraph<Self>, T), EngineError> {
        let engine = self.restore(engine)?;
        Ok((engine, copy(&self.origin)))
    }
}

impl<W: ClaimRecording> RunState<W> {
    /// A writer resuming `accepted`, as [`Self::new`] does.
    pub(crate) fn resume(
        recording: W,
        tenant: DataTenantId,
        row: StateRow,
        accepted: Recovered<W>,
        deadline: tokio::time::Instant,
        lost: CancellationToken,
    ) -> Self {
        let Recovered {
            position,
            mut state,
            origin,
            memory,
        } = accepted;
        state.identity.get_or_insert_with(|| row.identity.clone());
        let captured = recording.captured(&position, &state);
        Self {
            origin: Arc::new(origin),
            writer: Arc::new(Writer {
                recording,
                tenant,
                row: Arc::new(row),
                lost,
                held: Mutex::new(Held::new(state, position, memory, captured)),
                flushed: Notify::new(),
                released: Notify::new(),
            }),
            deadline,
        }
    }

    /// This same live state and writer behind the shared handle an engine's
    /// blocks hold, made only for a claim that dispatches.
    pub(crate) fn share(&self) -> Arc<Self> {
        Arc::new(Self {
            writer: Arc::clone(&self.writer),
            origin: Arc::clone(&self.origin),
            deadline: self.deadline,
        })
    }

    /// The instant this writer's attempt ends.
    #[must_use]
    pub const fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    /// An uncharged copy of the live state, which may hold changes not yet
    /// accepted, for inspecting a writer in tests.
    #[must_use]
    pub fn snapshot(&self) -> ExecutionState {
        self.writer.lock().state.clone()
    }

    /// The execution identifier this live state belongs to.
    #[must_use]
    pub fn execution_id(&self) -> ExecutionId {
        self.writer.row.execution_id
    }

    /// The subject and actor every revision, and the execution's result, are
    /// attributed to.
    #[must_use]
    pub fn attribution(&self) -> Attribution {
        self.writer.row.attribution
    }

    /// Account for what the outcome repeats of `spec`, which runs next.
    pub(crate) fn declare(&self, spec: &VerifierSpec) {
        self.writer.lock().captured.declare(spec);
    }

    /// Whether the execution can record nothing more but its failure.
    pub(crate) fn exhausted(&self) -> bool {
        self.writer.lock().captured.exhausted()
    }

    /// A copy of the terminal decision the live state holds, if any.
    #[must_use]
    pub fn decision(&self) -> Option<Decision> {
        self.writer.lock().decision()
    }

    /// The approval occurrences the live state records.
    #[must_use]
    pub fn approvals(&self) -> Vec<RecordedApproval> {
        self.writer.lock().state.approvals.clone()
    }

    /// Up to `limit` most recent persisted hosted Agent session turns recorded
    /// for `session_id` in the live state, in append order.
    #[must_use]
    pub fn agent_session_turns(&self, session_id: &str, limit: usize) -> Vec<serde_json::Value> {
        if limit == 0 {
            return Vec::new();
        }
        let held = self.writer.lock();
        let Some(turns) = held.state.agent_sessions.get(session_id) else {
            return Vec::new();
        };
        let start = turns.len().saturating_sub(limit);
        turns[start..].to_vec()
    }

    /// The session memory of this execution's Agents and the scope their
    /// session ids start with, for the host's
    /// [`AgentResources`](vala_verify_agent::AgentResources). Every claim of
    /// the execution gets the same scope, so a later one finds the sessions
    /// an earlier one recorded.
    #[must_use]
    pub fn agent_session(self: &Arc<Self>) -> (Arc<dyn AgentSession>, String) {
        let Writer { tenant, row, .. } = &*self.writer;
        (
            Arc::new(QueuedSession::new(Arc::clone(self))),
            format!("{tenant}:{}", row.execution_id),
        )
    }

    /// `engine` restoring this execution from the live state and recording
    /// into it. Where memory is limited, what the run copies of the state
    /// and the input is charged before it is copied.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`], having copied nothing, when the process
    /// has no memory for the copies now.
    pub fn restore(
        self: &Arc<Self>,
        engine: VerificationGraph,
    ) -> Result<VerificationGraph<Self>, EngineError> {
        let held = self.writer.lock();
        let state = &held.state;
        let restored = (
            &state.controls,
            &state.invocations,
            &state.agent_sessions,
            &*self.origin,
        );
        let memory = held.captured.restored(&restored).map_err(|_| {
            EngineError::Busy("the process has no memory to restore the execution".to_owned())
        })?;
        Ok(engine
            .with_restored_memory(memory)
            .with_checkpoints(Arc::clone(self), state))
    }

    /// Wait until an accepted revision holds every change made so far,
    /// without driving anything: the background flush writes them.
    ///
    /// A queued execution's terminal custody awaits this off its
    /// computation before its result is delivered; a cancelled waiter
    /// retracts nothing.
    ///
    /// # Errors
    /// Returns [`StateError::Stale`] once the writer broke or lost its
    /// lease.
    pub async fn persisted(&self) -> Result<(), StateError> {
        loop {
            let notified = self.writer.flushed.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let held = self.writer.lock();
                if !self.writer.current(&held) {
                    return Err(StateError::Stale);
                }
                if held.covered >= held.changes {
                    return Ok(());
                }
            }
            notified.await;
        }
    }

    /// The terminal decision the state holds, selecting `outcome` with a
    /// new result identity first when it holds none. A recorded failure is
    /// never superseded: once either is decided, every later entry returns
    /// the same decision. The decision is live; [`Self::persisted`] awaits
    /// its acceptance.
    ///
    /// # Errors
    /// Returns [`StateError::Stale`] when a new decision cannot be recorded
    /// because the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    pub fn select(
        &self,
        outcome: Retained<ExecutedOutcome>,
        started_at: DateTime<Utc>,
    ) -> Result<Decision, StateError> {
        self.decide(|| {
            Decision::Selected(Retained {
                memory: outcome.memory,
                value: TerminalSelection {
                    result_id: VerificationResultId::new_v7(),
                    started_at,
                    ended_at: Utc::now(),
                    outcome: outcome.value,
                },
            })
        })
    }

    /// The terminal decision the state holds, recording that the execution
    /// ended without an outcome, as `status` with `error`, first when it
    /// holds none. A selected outcome or an earlier failure is kept.
    ///
    /// # Errors
    /// As [`Self::select`].
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    pub fn fail(
        &self,
        status: VerificationExecutionStatus,
        error: &VerificationError,
    ) -> Result<Decision, StateError> {
        self.decide(|| {
            Decision::Failed(TerminalFailure {
                status,
                error: error.clone(),
                ended_at: Utc::now(),
            })
        })
    }

    /// A copy of the decision the state holds, else of `decision()`
    /// recorded as it. The check and the change share one memory lock, so
    /// two deciders never both decide. An outcome larger than the history
    /// still holds becomes the failure that says so.
    ///
    /// # Errors
    /// As [`Self::select`].
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush, or if the state holds no decision right after one
    /// was recorded under the same lock, which cannot happen.
    fn decide(&self, decision: impl FnOnce() -> Decision) -> Result<Decision, StateError> {
        let mut held = self.writer.lock();
        if let Some(decided) = held.decision() {
            return Ok(decided);
        }
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        let failure = match decision() {
            Decision::Selected(selected) => {
                if held
                    .captured
                    .close(&Fact::Selected(Cow::Borrowed(&selected.value)))
                {
                    held.state.terminal = Some(selected.value);
                    // A limited history already charged its own copy.
                    held.terminal_memory = selected.memory.filter(|_| !W::Captured::LIMITED);
                    None
                } else {
                    Some(TerminalFailure {
                        status: VerificationExecutionStatus::Errored,
                        error: exhausted(),
                        ended_at: selected.value.ended_at,
                    })
                }
            }
            Decision::Failed(mut failure) => {
                if W::Captured::LIMITED {
                    bound_message(&mut failure.error.message);
                }
                Some(failure)
            }
        };
        if let Some(failure) = failure {
            if !held.captured.close(&Fact::Failed(Cow::Borrowed(&failure))) {
                return Err(StateError::Stale);
            }
            held.state.failure = Some(failure);
        }
        held.state.input_waits.clear();
        self.writer.changed(&mut held);
        Ok(held
            .decision()
            .expect("the decision was just recorded in the live state"))
    }

    /// Record that the execution parks waiting for the deferred inputs
    /// `waiting` and the undecided approval occurrences `approvals`, because
    /// no runnable step remains; [`Self::persisted`] awaits the parked
    /// revision before the queue delivery is retired.
    ///
    /// Each occurrence not yet recorded is issued its [`approval_id`], so
    /// the same occurrence keeps one id across attempts and a decision can
    /// only address an occurrence this execution recorded.
    ///
    /// # Errors
    /// Returns [`StateError::Stale`] once the writer broke or lost its
    /// lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    pub fn wait(
        &self,
        waiting: BTreeSet<SlotName>,
        approvals: Vec<ApprovalOccurrence>,
    ) -> Result<(), StateError> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        let Held {
            state, captured, ..
        } = &mut *held;
        let mut changed = state.waiting != waiting;
        if changed {
            self.writer
                .capture(captured, &Fact::Waiting(Cow::Borrowed(&waiting)))
                .map_err(|_| StateError::Stale)?;
            state.waiting = waiting;
        }
        for occurrence in approvals {
            changed |= self
                .record_approval(state, captured, occurrence)
                .map_err(|_| StateError::Stale)?;
        }
        if changed {
            self.writer.changed(&mut held);
        }
        Ok(())
    }

    /// Record that deferred input `slot` was supplied from published
    /// evidence `evidence`, which also ends any wait for it, removing it from
    /// every task waiting for it and dropping a task left waiting for
    /// nothing, so a resumption reads exactly that evidence.
    ///
    /// # Errors
    /// Returns [`StateError::Stale`] once the writer broke or lost its
    /// lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    pub fn accept_evidence(&self, slot: &SlotName, evidence: EvidenceId) -> Result<(), StateError> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        // A refusal leaves only a failure to record, which reads none of this.
        if held.state.supply(slot, evidence) {
            let fact = Fact::Evidence {
                slot: Cow::Borrowed(slot),
                evidence,
            };
            self.writer
                .capture(&mut held.captured, &fact)
                .map_err(|_| StateError::Stale)?;
            self.writer.changed(&mut held);
        }
        Ok(())
    }

    /// The receipt `call` already holds in the live state, when it holds
    /// one, without changing the state. This lookup proposes no File: it
    /// ignores [`PublicationCall::objects`], so a retry finds its receipt
    /// before it touches scratch or storage. It answers
    /// [`PublicationAcceptance::StaleLease`] once the writer broke or lost
    /// its lease, so a replay is never the first success of a cancelled,
    /// expired, or reclaimed run.
    #[must_use]
    pub fn publication_receipt(&self, call: PublicationCall<'_>) -> Option<PublicationAcceptance> {
        let held = self.writer.lock();
        if !self.writer.current(&held) {
            return Some(PublicationAcceptance::StaleLease);
        }
        receipt(&held.state, call, None)
    }

    /// Accept `call`'s publication into the live state, once, within
    /// `budget`: the same call with the same name, arguments, and exact File
    /// descriptors replays; another holder of the name in the attempt, or
    /// the same call under another name, arguments, or descriptors, conflicts
    /// and leaves the accepted publication unchanged, even when a substitute
    /// File holds the same bytes; and a publication over a cumulative ceiling
    /// is refused. A writer that broke or lost its lease answers
    /// [`PublicationAcceptance::StaleLease`] and changes nothing.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    #[must_use]
    pub fn accept_publication(
        &self,
        call: PublicationCall<'_>,
        budget: PublicationBudget,
    ) -> PublicationAcceptance {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return PublicationAcceptance::StaleLease;
        }
        if let Some(found) = receipt(&held.state, call, Some(call.objects)) {
            return found;
        }
        let publications = &held.state.publications;
        if publications.len() >= budget.max_count as usize {
            return PublicationAcceptance::OverBudget(PublicationLimit::Count);
        }
        let retained = publications
            .iter()
            .map(|accepted| accepted.retained_bytes)
            .sum::<u64>();
        if retained.saturating_add(call.retained_bytes) > budget.max_bytes {
            return PublicationAcceptance::OverBudget(PublicationLimit::Bytes);
        }
        let Held {
            state, captured, ..
        } = &mut *held;
        let accepted = AcceptedPublication {
            sequence: state.sequence + 1,
            publication: call.publication.clone(),
            call_id: call.call_id.to_owned(),
            arguments: *call.arguments,
            objects: call.objects.to_vec(),
            retained_bytes: call.retained_bytes,
        };
        if self
            .writer
            .capture(captured, &Fact::Published(Cow::Borrowed(&accepted)))
            .is_err()
        {
            return PublicationAcceptance::StaleLease;
        }
        state.sequence = accepted.sequence;
        state.publications.push(accepted);
        self.writer.changed(&mut held);
        PublicationAcceptance::Accepted
    }

    /// Every publication `step` recorded in the live state, grouped by item,
    /// iteration, and attempt, in acceptance order within an attempt. Each
    /// was accepted before its step settled, so a dependent of the settled
    /// step reads its publications from memory.
    #[must_use]
    pub fn publications(&self, step: &TaskId) -> Vec<AcceptedPublication> {
        let held = self.writer.lock();
        let mut found: Vec<_> = held
            .state
            .publications
            .iter()
            .filter(|accepted| accepted.publication.producer.step_id == *step)
            .cloned()
            .collect();
        drop(held);
        found.sort_by_key(|accepted| {
            let producer = &accepted.publication.producer;
            (
                producer.item_index,
                producer.iteration_index,
                producer.attempt,
                accepted.sequence,
            )
        });
        found
    }

    /// Apply `change` to the live state as one change; the background flush
    /// persists it. `change` captures each fact it applies, and returns
    /// `false` when it changed nothing.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease, or
    /// `change`'s own refusal.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn change(
        &self,
        change: impl FnOnce(&mut ExecutionState, &mut W::Captured) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.change_with_memory(None, change)
    }

    /// Transfer newly retained buffers under the same lock as their state.
    ///
    /// # Errors
    /// Refused or stale changes leave the live state's accounting untouched.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn change_with_memory(
        &self,
        memory: Option<ByteCharge>,
        change: impl FnOnce(&mut ExecutionState, &mut W::Captured) -> Result<bool, String>,
    ) -> Result<(), String> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale.to_string());
        }
        let Held {
            state, captured, ..
        } = &mut *held;
        if change(state, captured)? {
            // A limited history already charged its own copy.
            if let Some(charge) = memory.filter(|_| !W::Captured::LIMITED) {
                match &mut held.action_memory {
                    Some(held) => held.merge(charge),
                    None => held.action_memory = Some(charge),
                }
            }
            self.writer.changed(&mut held);
        }
        Ok(())
    }

    /// Record `occurrence` in `state` under its [`approval_id`] unless it is
    /// already recorded, capture it, and report whether `state` changed.
    ///
    /// # Errors
    /// Returns the reason when it does not fit.
    fn record_approval(
        &self,
        state: &mut ExecutionState,
        captured: &mut W::Captured,
        occurrence: ApprovalOccurrence,
    ) -> Result<bool, String> {
        if state
            .approvals
            .iter()
            .any(|recorded| recorded.occurrence == occurrence)
        {
            return Ok(false);
        }
        let recorded = RecordedApproval {
            approval_id: approval_id(self.writer.row.execution_id, &occurrence),
            occurrence,
        };
        self.writer
            .capture(captured, &Fact::Approval(Cow::Borrowed(&recorded)))?;
        state.approvals.push(recorded);
        Ok(true)
    }
}

/// Most bytes of a failure's message a limited history keeps: with every
/// byte escaped, the failure still fits what is reserved for it.
const FAILURE_MESSAGE_BYTES: usize = 8 * 1024;

/// Cut `message` to [`FAILURE_MESSAGE_BYTES`], between characters.
fn bound_message(message: &mut String) {
    message.truncate(message.floor_char_boundary(FAILURE_MESSAGE_BYTES));
}

/// The receipt `call` holds in `state`: replayed with the accepted kind for
/// the same call, name, and arguments, a conflict for any other holder of
/// the name in the producer attempt or for the same call under another name
/// or arguments, or `None` while both the name and the call are free.
///
/// `proposed` is the File descriptors an acceptance supplies, which must
/// equal the accepted ones exactly, their upload paths included; a lookup
/// that supplies none passes `None`.
fn receipt(
    state: &ExecutionState,
    call: PublicationCall<'_>,
    proposed: Option<&[StoredObjectRef]>,
) -> Option<PublicationAcceptance> {
    let wanted = call.publication;
    state
        .publications
        .iter()
        .find(|accepted| {
            accepted.publication.producer == wanted.producer
                && (accepted.publication.name == wanted.name || accepted.call_id == call.call_id)
        })
        .map(|accepted| {
            if accepted.call_id == call.call_id
                && accepted.publication.name == wanted.name
                && accepted.arguments == *call.arguments
                && proposed.is_none_or(|objects| accepted.objects == objects)
            {
                PublicationAcceptance::Replayed(accepted.publication.content.kind())
            } else {
                PublicationAcceptance::Conflict
            }
        })
}

impl<W: ClaimRecording> Checkpoints for RunState<W> {
    const LIMITED: bool = W::Captured::LIMITED;

    type Room = KeptRoom<W>;

    /// Keep room for `growth` in the execution's history, waiting while only
    /// other rooms leave none.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`] when the process has no memory for it
    /// now, which changes nothing, and [`EngineError::Checkpoint`] when the
    /// history can never hold it, it guarantees no maximum, or the writer
    /// broke or lost its lease.
    async fn admit(&self, growth: Growth<'_>) -> Result<KeptRoom<W>, EngineError> {
        let need = Need::of(&growth).map_err(|error| EngineError::Checkpoint(error.to_string()))?;
        let settles = match growth {
            Growth::Settlement(producer, _) => Some(producer),
            _ => None,
        };
        loop {
            let released = self.writer.released.notified();
            let mut released = std::pin::pin!(released);
            released.as_mut().enable();
            let reserved = {
                let mut held = self.writer.lock();
                if !self.writer.current(&held) {
                    return Err(EngineError::Checkpoint(StateError::Stale.to_string()));
                }
                let sequence = settles.and_then(|producer| {
                    let unsettled = |record: &&InvocationRecord| {
                        record.producer == *producer && record.settlement.is_none()
                    };
                    let record = held.state.invocations.iter().rev().find(unsettled)?;
                    Some(record.sequence)
                });
                held.captured.reserve(&need, sequence)
            };
            match reserved {
                Reserved::Room(id) => {
                    return Ok(KeptRoom {
                        writer: Arc::clone(&self.writer),
                        id,
                    });
                }
                Reserved::Later => {}
                Reserved::Pressure => {
                    return Err(EngineError::Busy(
                        "the process has no memory for what the block may record".to_owned(),
                    ));
                }
                Reserved::Never => {
                    self.writer.released.notify_waiters();
                    return Err(EngineError::Checkpoint(exhausted().message));
                }
            }
            tokio::select! {
                () = released => {}
                () = self.writer.lost.cancelled() => {}
            }
        }
    }

    /// Account for the `evidence` only the outcome will hold.
    ///
    /// # Errors
    /// Returns a bounded reason when it is more than there was room for or
    /// the writer broke or lost its lease.
    fn evidence(
        &self,
        producer: Option<&Producer>,
        evidence: &BTreeMap<SlotName, InputDeclaration>,
    ) -> Result<(), String> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale.to_string());
        }
        let fits = held.captured.evidence(producer, evidence);
        drop(held);
        // Reported evidence may leave room for others, and a refusal ends
        // every wait for it.
        self.writer.released.notify_waiters();
        if fits {
            Ok(())
        } else {
            Err(exhausted().message)
        }
    }

    /// Record in the live state that the attempt `producer` started.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn begin(&self, producer: &Producer) -> Result<(), String> {
        self.change(|state, captured| {
            let sequence = state.sequence + 1;
            let fact = Fact::Began {
                sequence,
                producer: Cow::Borrowed(producer),
            };
            self.writer.capture(captured, &fact)?;
            state.sequence = sequence;
            state.invocations.push(InvocationRecord {
                sequence,
                producer: producer.clone(),
                settlement: None,
                tool_calls_spent: 0,
                released: false,
            });
            Ok(true)
        })
    }

    /// Record in the live state that the unsettled attempt `producer`,
    /// refused capacity or its definition after its host work settled, had
    /// spent `tool_calls_spent` tool requests, so a reclaimed invocation
    /// resumes from that count.
    ///
    /// An attempt that retained nothing is released: it spends no retry, so
    /// a later attempt replays it. One that already accepted a publication
    /// stays a spent attempt: its retained work stays attributed to it, so
    /// restoration starts fresh work at the next attempt.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn forget(&self, producer: &Producer, tool_calls_spent: u32) -> Result<(), String> {
        self.change(|state, captured| {
            let retained = state
                .publications
                .iter()
                .any(|accepted| &accepted.publication.producer == producer);
            let Some(record) = state.invocations.iter_mut().find(|record| {
                &record.producer == producer && record.settlement.is_none() && !record.released
            }) else {
                return Ok(false);
            };
            let tool_calls = record.tool_calls_spent.max(tool_calls_spent);
            let fact = Fact::Spent {
                sequence: record.sequence,
                tool_calls,
                released: !retained,
            };
            self.writer.capture(captured, &fact)?;
            record.tool_calls_spent = tool_calls;
            record.released = !retained;
            Ok(true)
        })
    }

    /// Raise the live record of the unsettled attempt `producer` to
    /// `tool_calls_spent` requests; the background flush persists it.
    ///
    /// A broken writer records nothing; its next recorded change reports it.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn spent(&self, producer: &Producer, tool_calls_spent: u32) {
        let recorded = self.change(|state, captured| {
            let Some(record) = state.invocations.iter_mut().find(|record| {
                &record.producer == producer && record.settlement.is_none() && !record.released
            }) else {
                return Ok(false);
            };
            if record.tool_calls_spent >= tool_calls_spent {
                return Ok(false);
            }
            let fact = Fact::Spent {
                sequence: record.sequence,
                tool_calls: tool_calls_spent,
                released: false,
            };
            self.writer.capture(captured, &fact)?;
            record.tool_calls_spent = tool_calls_spent;
            Ok(true)
        });
        if let Err(reason) = recorded {
            tracing::debug!(%reason, "a tool spend was not recorded");
        }
    }

    /// Record `settled` in the live state as the settlement of the attempt
    /// `producer`, once.
    ///
    /// # Errors
    /// Returns a bounded reason when the attempt is not recorded unsettled or
    /// the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn settle(
        &self,
        producer: &Producer,
        settled: Retained<InvocationSettlement>,
    ) -> Result<(), String> {
        self.change_with_memory(settled.memory, |state, captured| {
            let record = state
                .invocations
                .iter_mut()
                .find(|record| {
                    &record.producer == producer && record.settlement.is_none() && !record.released
                })
                .ok_or_else(|| "the invocation attempt is not recorded unsettled".to_owned())?;
            let fact = Fact::Settled {
                sequence: record.sequence,
                settlement: Cow::Borrowed(&settled.value),
            };
            self.writer.capture(captured, &fact)?;
            record.settlement = Some(settled.value);
            Ok(true)
        })
    }

    /// Record the scheduling decision `control` in the live state once;
    /// recording the same decision again changes nothing.
    ///
    /// # Errors
    /// Returns a bounded reason when another decision about the same step is
    /// already recorded, since a recorded decision is final, or the writer
    /// broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn control(&self, control: &ControlRecord) -> Result<(), String> {
        self.change(|state, captured| {
            match state
                .controls
                .iter()
                .find(|recorded| recorded.decides_same(control))
            {
                Some(recorded) if recorded == control => Ok(false),
                Some(_) => {
                    Err("a different decision about the step is already recorded".to_owned())
                }
                None => {
                    self.writer
                        .capture(captured, &Fact::Control(Cow::Borrowed(control)))?;
                    state.controls.push(control.clone());
                    Ok(true)
                }
            }
        })
    }

    /// Record the reached approval `occurrence` in the live state under its
    /// stable [`approval_id`], so it can be decided before the execution
    /// parks; recording it again changes nothing.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String> {
        self.change(|state, captured| self.record_approval(state, captured, occurrence.clone()))
    }

    /// Replace the live state's task input waits with `waits`; the same
    /// snapshot again changes nothing, so it stages no new revision.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn waits(&self, waits: &[InputWait]) -> Result<(), String> {
        self.change(|state, captured| {
            if state.input_waits == waits {
                return Ok(false);
            }
            self.writer
                .capture(captured, &Fact::InputWaits(Cow::Borrowed(waits)))?;
            waits.clone_into(&mut state.input_waits);
            Ok(true)
        })
    }
}

impl<W: ClaimRecording> SessionState for RunState<W> {
    const LIMITED: bool = W::Captured::LIMITED;

    /// The live state's checkpoint, which may not be accepted yet.
    fn checkpoint(&self, session_id: &str) -> Option<serde_json::Value> {
        let held = self.writer.lock();
        held.state.agent_session_checkpoint(session_id).cloned()
    }

    /// Whether the history has room for the turn of another model call; none
    /// is left once it refused one.
    fn admits_turn(&self, session_id: &str) -> bool {
        let admitted = self.writer.lock().captured.admits_turn(session_id);
        if !admitted {
            self.writer.released.notify_waiters();
        }
        admitted
    }

    /// Record `turn` in the live state; the background flush persists it.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn record(&self, session_id: &str, turn: serde_json::Value) -> Result<(), String> {
        self.change(|state, captured| {
            let fact = Fact::Turn {
                session: Cow::Borrowed(session_id),
                turn: Cow::Borrowed(&turn),
            };
            self.writer.capture(captured, &fact)?;
            state.record_agent_session_turn(session_id, turn);
            Ok(true)
        })
    }
}

/// A [`WyrdError`] for state an inspection read cannot use now.
impl From<StateError> for WyrdError {
    fn from(error: StateError) -> Self {
        tracing::warn!(%error, "the execution state cannot be read");
        Self::from(wyrd_spec::vala::BifrostError::QueryVisibilityUnavailable)
    }
}

#[cfg(test)]
pub(crate) mod tests;
