//! The recoverable state of one running Verifier execution.
//!
//! [`RunState`] is the one owner of a queued execution's [`ExecutionState`]
//! while it runs; direct executions have no recoverable state. Steps validate and change
//! the live state in memory under a short lock and return at once: no step
//! waits for SQL, a lease confirmation, outbox capacity, or a Scribe
//! acknowledgement. A background flush persists the state: it freezes every
//! change so far into the next complete revision, one at a time, so changes
//! made while a revision is in flight coalesce into the one after it. Every
//! revision is one `bifrost.verification.execution_events` row written under
//! a batch id derived from its execution and revision, so the first batch
//! Scribe fences keeps the revision and another writer's different rows for
//! it are refused as a batch conflict. Recovery reads only Bifrost: the
//! newest revision a query sees. A revision accepted but not visible yet,
//! such as one a Scribe unavailable to the read still holds, is missed, so
//! recovery resumes from the older one; the resumed writer's next revision
//! then reuses the held revision's batch id with different rows, is
//! refused, and breaks the writer, so stale progress never overwrites
//! accepted progress and the run retries. Live progress not yet accepted is
//! lost with its process.
//!
//! A writer stages each revision on a reserved outbox slot, waiting for
//! capacity in background, and retries until it is accepted or its lease is
//! lost; a refused revision, an unknown acceptance, or a lost lease breaks
//! the writer, whose next step then fails. Its terminal custody awaits
//! [`RunState::persisted`] off its computation. A delayed old
//! worker can race a replacement for one revision; whichever batch is fenced
//! first keeps it, and the other writer breaks.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use vala_bifrost_redux::tables::staged::StagedRow;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{
    ApprovalId, CardUid, EvidenceId, ExecutionId, SlotName, VerificationResultId,
};
use wyrd_spec::storage::StoredObjectRef;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, InputWait, InvocationSettlement, Producer, Publication, PublicationKind,
};
use wyrd_spec::verification::state::{
    AcceptedPublication, ApprovalOccurrence, ControlRecord, ExecutionIdentity, ExecutionState,
    ExecutionStateError, InvocationRecord, RecordedApproval, TerminalFailure, TerminalSelection,
};
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use super::inputs::InputResolver;
use super::results::{ResultPayloadBuilder, ResultRun};
use crate::scribe_outbox::{ScribeOutbox, ScribeSink, ScribeWrite, revision_batch_id};
use crate::state::AppState;
use vala_verify::blocks::Retained;
use wyrd_runtime::outbox::Reservation;
use wyrd_runtime::resources::{ByteCharge, Workload, WorkloadManager};

/// The table every revision is a row of, and the logical table of every
/// revision's batch fence.
pub(crate) const STATE_TABLE: &str = "bifrost.verification.execution_events";

/// The batch identity of `revision` of `execution`'s state, which the
/// outbox writes under its [`revision_fence`].
///
/// Derived from both, so every writer of one revision offers the same batch
/// id: an honest retry dedups and a different revision's rows conflict.
#[must_use]
pub fn revision_batch(execution: ExecutionId, revision: i64) -> uuid::Uuid {
    let digest = Sha256::new()
        .chain_update(execution.as_uuid().as_bytes())
        .chain_update(revision.to_be_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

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

/// The Scribe batch id `tenant`'s `revision` of `execution` is written
/// under, which Scribe's retry dedupe keys the revision's receipt by.
#[must_use]
pub fn revision_fence(tenant: DataTenantId, execution: ExecutionId, revision: i64) -> uuid::Uuid {
    revision_batch_id(tenant, revision_batch(execution, revision))
}

/// Why an execution's state cannot be used.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StateError {
    /// The state cannot be read or written now: its query failed or Scribe
    /// has no capacity. Recovery is retried.
    #[error("the execution state is unavailable: {0}")]
    Unavailable(String),
    /// The accepted revision is in a format this worker does not run.
    #[error(transparent)]
    Incompatible(#[from] ExecutionStateError),
    /// A revision was refused, could not be staged, or its acceptance is
    /// unknown; this writer releases nothing more.
    #[error("the execution state no longer accepts this writer's changes")]
    Stale,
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
    /// The execution's subject and actor, which Scribe stamps on each row.
    pub attribution: Attribution,
    /// The exact identity every revision records.
    pub identity: ExecutionIdentity,
}

/// A stand-in identity naming `verifier` and `subject` by UID, for writers
/// whose exact names do not matter.
///
/// # Panics
/// Panics only if its static name or version failed to parse, which they
/// never do.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn stand_in_identity(verifier: &CardUid, subject: &CardUid) -> ExecutionIdentity {
    let exact = |kind, name: &str, uid: &CardUid| wyrd_spec::reference::CardRef {
        kind,
        name: wyrd_spec::ids::CardName::new(name).expect("a static Card name is valid"),
        version: wyrd_semver::VersionBlock::parse("1.0.0").expect("a static version is valid"),
        uid: Some(uid.clone()),
    };
    ExecutionIdentity {
        verifier: exact(
            wyrd_spec::envelope::CardKind::Verifier,
            "verifier",
            verifier,
        ),
        subject: exact(wyrd_spec::envelope::CardKind::Model, "subject", subject),
        deployment_environment: None,
        group_id: None,
        owner_card_uid: None,
    }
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
    /// in this attempt, or the same call already published another name.
    Conflict,
    /// Accepting it would cross a cumulative ceiling; nothing changed.
    OverBudget(PublicationLimit),
    /// The writer no longer holds the state, its lease, or its deadline;
    /// nothing changed.
    StaleLease,
}

/// How long a queued writer waits for outbox capacity in one reservation
/// before it waits again; its lease's loss ends the wait at once.
const CAPACITY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The live state, and how much of it Scribe accepted from this writer.
struct Held {
    /// The live state steps read and change.
    state: ExecutionState,
    /// Hosted outputs retained by this claim's invocation settlements.
    action_memory: Option<ByteCharge>,
    /// Hosted outputs moved into the terminal selection.
    terminal_memory: Option<ByteCharge>,
    /// Changes applied to `state` since the claim; a change's ticket is this
    /// count once it is applied.
    changes: u64,
    /// The accepted revision; 0 before any.
    revision: i64,
    /// The last change the accepted revision holds.
    covered: u64,
    /// Whether the background flush is running; at most one per writer, so
    /// at most one frozen revision of the execution exists at a time.
    writing: bool,
    /// Set once a revision was refused, its acceptance is unknown, or the
    /// writer's lease was lost; this writer records nothing more.
    broken: bool,
}

impl Held {
    /// `state`, accepted at `revision`, with nothing pending.
    const fn new(state: ExecutionState, revision: i64) -> Self {
        Self {
            state,
            action_memory: None,
            terminal_memory: None,
            changes: 0,
            revision,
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
                Decision::Selected(Retained {
                    memory: self.settlement_memory(false),
                    value: selection.clone(),
                })
            })
            .or_else(|| self.state.failure.clone().map(Decision::Failed))
    }
}

/// One writer's live state and its background persistence: everything a
/// revision is written with, shared with the flush that writes it.
struct Writer {
    /// The process workloads whose CPU lanes prepare each revision as the
    /// execution's tenant's verification work.
    workloads: WorkloadManager,
    /// The outbox every revision is staged on.
    outbox: Arc<ScribeOutbox>,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The identities every revision's row records.
    row: Arc<StateRow>,
    /// The execution's lease-loss token, which ends its writes and fails its
    /// later changes.
    lost: CancellationToken,
    /// The live state and its acceptance, locked only to read or change
    /// memory, never across encoding or IO.
    held: Mutex<Held>,
    /// Notified whenever the flush accepts a revision, breaks, or stops.
    flushed: Notify,
}

impl Writer {
    /// The live state under its short lock.
    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this writer may change the state: nothing broke it and its
    /// lease has not been lost.
    fn current(&self, held: &Held) -> bool {
        !held.broken && !self.lost.is_cancelled()
    }

    /// Record one change applied to `held`'s state and start the background
    /// flush unless one is running.
    fn changed(self: &Arc<Self>, held: &mut Held) {
        held.changes += 1;
        if !held.writing {
            held.writing = true;
            tokio::spawn(Arc::clone(self).flush());
        }
    }

    /// Persist every change in background until an accepted revision holds
    /// the latest one or the writer breaks.
    ///
    /// Each turn first reserves the revision's outbox slot, then copies the
    /// live state, every change so far, under the short lock, prepares the
    /// copy's row off the lock on the blocking pool, holding a shared CPU
    /// lane as the tenant's verification work only while it encodes, and
    /// stages it at once, weighing exactly that row. Changes made while a
    /// revision is in flight coalesce into the one after it, and only one
    /// frozen copy exists at a time. A copy that cannot be prepared breaks
    /// the writer.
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
            let written = match self.reserve().await {
                Some(slot) => {
                    let (revision, covers, state) = {
                        let held = self.lock();
                        (
                            held.revision + 1,
                            held.changes,
                            Retained {
                                memory: held.settlement_memory(true),
                                value: held.state.clone(),
                            },
                        )
                    };
                    let row = Arc::clone(&self.row);
                    // Preparation is mandatory drain: it begins without
                    // admission, so memory pressure never holds it, and
                    // takes a CPU lane only while it encodes.
                    let work =
                        self.workloads
                            .begin(Workload::Verification, Some(self.tenant), None);
                    let workloads = self.workloads.clone();
                    let prepared = tokio::task::spawn_blocking(move || {
                        workloads
                            .lanes()
                            .run_blocking(work.context(), || Checkpoint::new(revision, &state, row))
                    })
                    .await;
                    let accepted = match prepared {
                        Ok(Ok(checkpoint)) => self.write(slot, revision, checkpoint).await,
                        Ok(Err(error)) => {
                            tracing::warn!(execution_id = %self.row.execution_id, revision, %error, "an execution state revision cannot be prepared");
                            false
                        }
                        Err(error) => std::panic::resume_unwind(error.into_panic()),
                    };
                    Some((revision, covers, accepted))
                }
                None => None,
            };
            {
                let mut held = self.lock();
                match written {
                    Some((revision, covers, true)) => {
                        held.revision = revision;
                        held.covered = covers;
                    }
                    Some((revision, _, false)) => {
                        tracing::warn!(execution_id = %self.row.execution_id, revision, "an execution state revision was not accepted; its writer stops");
                        held.broken = true;
                    }
                    None => {
                        tracing::warn!(execution_id = %self.row.execution_id, "the execution's lease was lost before its next revision was staged; its writer stops");
                        held.broken = true;
                    }
                }
            }
            self.flushed.notify_waiters();
        }
    }

    /// Reserve one outbox slot for the next revision, waiting for capacity
    /// while the outbox is full, so a revision is never shed; `None` once
    /// the lease is lost. Nothing here holds the state's lock.
    async fn reserve(&self) -> Option<Reservation<ScribeSink>> {
        loop {
            tokio::select! {
                biased;
                () = self.lost.cancelled() => return None,
                reserved = self.outbox.reserve_until(1, std::time::Instant::now() + CAPACITY_WAIT) => {
                    if let Ok(slot) = reserved {
                        return Some(slot);
                    }
                }
            }
        }
    }

    /// Stage the prepared `checkpoint` as `revision` on its reserved `slot`
    /// under the revision's batch identity and wait for Scribe to accept it,
    /// returning whether it did.
    ///
    /// Staging charges the checkpoint's weight, its prepared row, to the
    /// outbox and the process memory ledger until it is written; its lease's
    /// loss ends the wait. Nothing here holds the state's lock.
    async fn write(
        &self,
        slot: Reservation<ScribeSink>,
        revision: i64,
        checkpoint: Checkpoint,
    ) -> bool {
        let (sender, acked) = oneshot::channel();
        let write = ScribeWrite::ExecutionState {
            batch: revision_batch(self.row.execution_id, revision),
            checkpoint: Arc::new(checkpoint),
            attribution: self.row.attribution,
            acked: Mutex::new(Some(sender)),
        };
        slot.stage(self.tenant, write);
        tokio::select! {
            biased;
            () = self.lost.cancelled() => false,
            acked = acked => acked.is_ok(),
        }
    }
}
/// One frozen revision staged on the Scribe outbox, its row prepared once
/// before staging, so every retry of the revision submits the same row and
/// the outbox charges exactly that row.
#[derive(Debug)]
pub struct Checkpoint {
    /// The identities its row records.
    row: Arc<StateRow>,
    /// The prepared `bifrost.verification.execution_events` row.
    prepared: StagedRow,
}

impl Checkpoint {
    /// `state` frozen as `revision` of the execution `row` identifies,
    /// prepared as its row. Run off any lock: this encodes the state.
    ///
    /// # Errors
    /// Returns the encoding error's message when the state does not encode
    /// as JSON, or its checkpoint row does not build, such as when the value
    /// exceeds a Variant bound.
    pub fn new(revision: i64, state: &ExecutionState, row: Arc<StateRow>) -> Result<Self, String> {
        let value = serde_json::to_value(state).map_err(|error| error.to_string())?;
        let prepared = ResultPayloadBuilder::new(
            ResultRun {
                execution_id: row.execution_id,
                run_id: row.run_id.as_ref(),
                verifier_version: "",
                card_uid: &row.card_uid,
                subject: None,
                owner_card_uid: row.owner_card_uid.as_ref(),
                group_id: None,
                deployment_environment: row.deployment_environment.as_deref(),
                binding_id: None,
                trigger: None,
                window: None,
            },
            &row.verifier_uid,
            Utc::now(),
            Utc::now(),
        )
        .checkpoint(revision, state.terminal.is_some(), &value)
        .map(|row| row.row)
        .map_err(|error| error.to_string())?;
        Ok(Self { row, prepared })
    }

    /// A revision whose row is already prepared, such as one written in
    /// another state format.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn prepared(row: Arc<StateRow>, prepared: StagedRow) -> Self {
        Self { row, prepared }
    }

    /// The execution whose revision this is.
    #[must_use]
    pub fn execution_id(&self) -> ExecutionId {
        self.row.execution_id
    }

    /// Memory the outbox charges while the revision waits: its prepared
    /// row, so admission, every retry, and release charge the same.
    #[must_use]
    pub fn weight(&self) -> usize {
        self.prepared.owned_bytes()
    }

    /// The revision's prepared `bifrost.verification.execution_events` row.
    #[must_use]
    pub const fn row(&self) -> &StagedRow {
        &self.prepared
    }
}

/// The recoverable state of one running execution and its only writer.
///
/// Steps change the live state in memory and return at once; a background
/// flush persists it as revisions. A queued execution's terminal custody
/// awaits [`Self::persisted`] off its computation.
pub struct RunState {
    /// The live state and its background persistence.
    writer: Arc<Writer>,
    /// The instant this writer's attempt ends.
    deadline: tokio::time::Instant,
}

impl RunState {
    /// Recover `tenant`'s execution state for a new writer whose attempt
    /// ends at `deadline`, through `records`, whose read authority must cover
    /// `bifrost.verification.execution_events`. `lost` is its lease-loss
    /// token.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when the state cannot be read,
    /// and [`StateError::Incompatible`] for a revision in another format.
    pub async fn recover(
        app: &AppState,
        outbox: Arc<ScribeOutbox>,
        tenant: DataTenantId,
        row: StateRow,
        deadline: tokio::time::Instant,
        lost: CancellationToken,
        records: &InputResolver<'_>,
    ) -> Result<Self, StateError> {
        let (revision, state) = Self::accepted(row.execution_id, records).await?;
        Ok(Self::at(
            app.resources.workloads().clone(),
            outbox,
            tenant,
            row,
            deadline,
            lost,
            state,
            revision,
        ))
    }

    /// A writer of `state`, accepted at `revision`, which records `row`'s
    /// identity unless the state already holds one and prepares each
    /// revision on `workloads`' CPU lanes. `lost` is the execution's
    /// lease-loss token. The live state is a small graph left to aggregate
    /// pressure; only its staged revisions are charged.
    #[expect(clippy::too_many_arguments, reason = "one writer input per argument")]
    pub(crate) fn at(
        workloads: WorkloadManager,
        outbox: Arc<ScribeOutbox>,
        tenant: DataTenantId,
        row: StateRow,
        deadline: tokio::time::Instant,
        lost: CancellationToken,
        mut state: ExecutionState,
        revision: i64,
    ) -> Self {
        state.identity.get_or_insert_with(|| row.identity.clone());
        Self {
            writer: Arc::new(Writer {
                workloads,
                outbox,
                tenant,
                row: Arc::new(row),
                lost,
                held: Mutex::new(Held::new(state, revision)),
                flushed: Notify::new(),
            }),
            deadline,
        }
    }

    /// The instant this writer's attempt ends.
    #[must_use]
    pub const fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    /// The newest readable revision and state of `execution`, without
    /// writing it, so inspecting a running execution never shuts out its
    /// writer; fresh at revision 0 when no revision is readable.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when the state cannot be read, and
    /// [`StateError::Incompatible`] when it is in another format.
    pub async fn accepted(
        execution: ExecutionId,
        records: &InputResolver<'_>,
    ) -> Result<(i64, ExecutionState), StateError> {
        match records
            .latest_state(execution)
            .await
            .map_err(|error| StateError::Unavailable(error.to_string()))?
        {
            Some((revision, value)) => Ok((revision, ExecutionState::decode(value)?)),
            None => Ok((0, ExecutionState::fresh())),
        }
    }

    /// An uncharged copy of the live state, which may hold changes not yet
    /// accepted, for tests to inspect.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn snapshot(&self) -> ExecutionState {
        self.writer.lock().state.clone()
    }

    /// The execution identifier this live state belongs to.
    #[must_use]
    pub fn execution_id(&self) -> ExecutionId {
        self.writer.row.execution_id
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

    /// Record one serialized hosted Agent session turn for `session_id` in the
    /// live state and wake the background lease-fenced flusher.
    ///
    /// When `turn` carries a compaction checkpoint, superseded prior turns for
    /// `session_id` are pruned before appending so retained state stays
    /// bounded.
    ///
    /// # Errors
    /// Returns [`StateError::Stale`] once the writer broke or lost its lease.
    pub fn record_agent_session_turn(
        &self,
        session_id: &str,
        turn: serde_json::Value,
    ) -> Result<(), StateError> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        held.state.record_agent_session_turn(session_id, turn);
        self.writer.changed(&mut held);
        Ok(())
    }

    /// `engine` restoring this execution from the live state, recording
    /// into `store`.
    pub fn restore(
        &self,
        engine: vala_verify::blocks::VerificationEngine,
        store: Arc<dyn vala_verify::blocks::Checkpoints>,
    ) -> vala_verify::blocks::VerificationEngine {
        engine.with_checkpoints(store, &self.writer.lock().state)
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
    /// two deciders never both decide.
    ///
    /// # Errors
    /// As [`Self::select`].
    ///
    /// # Panics
    /// Panics if the state holds no decision right after one was recorded
    /// under the same lock, which cannot happen.
    fn decide(&self, decision: impl FnOnce() -> Decision) -> Result<Decision, StateError> {
        let mut held = self.writer.lock();
        if let Some(decided) = held.decision() {
            return Ok(decided);
        }
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        match decision() {
            Decision::Selected(selected) => {
                held.state.terminal = Some(selected.value);
                held.terminal_memory = selected.memory;
            }
            Decision::Failed(failure) => held.state.failure = Some(failure),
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
    pub fn wait(
        &self,
        waiting: BTreeSet<SlotName>,
        approvals: Vec<ApprovalOccurrence>,
    ) -> Result<(), StateError> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        let mut changed = held.state.waiting != waiting;
        held.state.waiting = waiting;
        for occurrence in approvals {
            if record_approval(&mut held.state, self.writer.row.execution_id, occurrence) {
                changed = true;
            }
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
    pub fn accept_evidence(&self, slot: &SlotName, evidence: EvidenceId) -> Result<(), StateError> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale);
        }
        let mut waited = held.state.waiting.remove(slot);
        for wait in &mut held.state.input_waits {
            waited |= wait.slots.remove(slot);
        }
        held.state.input_waits.retain(|wait| !wait.slots.is_empty());
        if held.state.evidence.insert(slot.clone(), evidence) != Some(evidence) || waited {
            self.writer.changed(&mut held);
        }
        Ok(())
    }

    /// The receipt `call` already holds in the live state, when it holds
    /// one, without changing the state; [`PublicationAcceptance::StaleLease`]
    /// once the writer broke or lost its lease, so a replay is never the
    /// first success of a cancelled, expired, or reclaimed run.
    #[must_use]
    pub fn publication_receipt(&self, call: PublicationCall<'_>) -> Option<PublicationAcceptance> {
        let held = self.writer.lock();
        if !self.writer.current(&held) {
            return Some(PublicationAcceptance::StaleLease);
        }
        receipt(&held.state, call)
    }

    /// Accept `call`'s publication into the live state, once, within
    /// `budget`: the same call with the same name and arguments replays,
    /// another holder of the name in the attempt, or the same call under
    /// another name or arguments, conflicts, and a publication over a
    /// cumulative ceiling is refused. A writer that broke or lost its lease
    /// answers [`PublicationAcceptance::StaleLease`] and changes nothing.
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
        if let Some(found) = receipt(&held.state, call) {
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
        let state = &mut held.state;
        state.sequence += 1;
        state.publications.push(AcceptedPublication {
            sequence: state.sequence,
            publication: call.publication.clone(),
            call_id: call.call_id.to_owned(),
            arguments: *call.arguments,
            objects: call.objects.to_vec(),
            retained_bytes: call.retained_bytes,
        });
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
    /// persists it. `change` returns `false` when it changed nothing.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease, or
    /// `change`'s own refusal.
    fn change(
        &self,
        change: impl FnOnce(&mut ExecutionState) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.change_with_memory(None, change)
    }

    /// Transfer newly retained buffers under the same lock as their state.
    ///
    /// # Errors
    /// Refused or stale changes leave the live state's accounting untouched.
    fn change_with_memory(
        &self,
        memory: Option<ByteCharge>,
        change: impl FnOnce(&mut ExecutionState) -> Result<bool, String>,
    ) -> Result<(), String> {
        let mut held = self.writer.lock();
        if !self.writer.current(&held) {
            return Err(StateError::Stale.to_string());
        }
        if change(&mut held.state)? {
            if let Some(charge) = memory {
                match &mut held.action_memory {
                    Some(held) => held.merge(charge),
                    None => held.action_memory = Some(charge),
                }
            }
            self.writer.changed(&mut held);
        }
        Ok(())
    }
}

/// Record `occurrence` in `state` under its [`approval_id`] for `execution`
/// unless it is already recorded, and report whether `state` changed.
fn record_approval(
    state: &mut ExecutionState,
    execution: ExecutionId,
    occurrence: ApprovalOccurrence,
) -> bool {
    if state
        .approvals
        .iter()
        .any(|recorded| recorded.occurrence == occurrence)
    {
        return false;
    }
    state.approvals.push(RecordedApproval {
        approval_id: approval_id(execution, &occurrence),
        occurrence,
    });
    true
}

/// The receipt `call` holds in `state`: replayed with the accepted kind for
/// the same call, name, and arguments, a conflict for any other holder of
/// the name in the producer attempt or for the same call under another name
/// or arguments, or `None` while both the name and the call are free.
fn receipt(state: &ExecutionState, call: PublicationCall<'_>) -> Option<PublicationAcceptance> {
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
            {
                PublicationAcceptance::Replayed(accepted.publication.content.kind())
            } else {
                PublicationAcceptance::Conflict
            }
        })
}

#[async_trait::async_trait]
impl vala_verify::blocks::Checkpoints for RunState {
    /// Record in the live state that the attempt `producer` started.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    async fn begin(&self, producer: &Producer) -> Result<(), String> {
        self.change(|state| {
            state.sequence += 1;
            state.invocations.push(InvocationRecord {
                sequence: state.sequence,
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
    async fn forget(&self, producer: &Producer, tool_calls_spent: u32) -> Result<(), String> {
        self.change(|state| {
            let retained = state
                .publications
                .iter()
                .any(|accepted| &accepted.publication.producer == producer);
            let Some(record) = state.invocations.iter_mut().find(|record| {
                &record.producer == producer && record.settlement.is_none() && !record.released
            }) else {
                return Ok(false);
            };
            record.tool_calls_spent = record.tool_calls_spent.max(tool_calls_spent);
            record.released = !retained;
            Ok(true)
        })
    }

    /// Raise the live record of the unsettled attempt `producer` to
    /// `tool_calls_spent` requests; the background flush persists it.
    ///
    /// A broken writer records nothing; its next awaited change reports it.
    fn spent(&self, producer: &Producer, tool_calls_spent: u32) {
        let recorded = self.change(|state| {
            let Some(record) = state.invocations.iter_mut().find(|record| {
                &record.producer == producer && record.settlement.is_none() && !record.released
            }) else {
                return Ok(false);
            };
            let raised = record.tool_calls_spent < tool_calls_spent;
            record.tool_calls_spent = record.tool_calls_spent.max(tool_calls_spent);
            Ok(raised)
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
    async fn settle(
        &self,
        producer: &Producer,
        settled: Retained<InvocationSettlement>,
    ) -> Result<(), String> {
        self.change_with_memory(settled.memory, |state| {
            let record = state
                .invocations
                .iter_mut()
                .find(|record| {
                    &record.producer == producer && record.settlement.is_none() && !record.released
                })
                .ok_or_else(|| "the invocation attempt is not recorded unsettled".to_owned())?;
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
    async fn control(&self, control: &ControlRecord) -> Result<(), String> {
        self.change(|state| {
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
    async fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String> {
        let execution = self.writer.row.execution_id;
        self.change(|state| Ok(record_approval(state, execution, occurrence.clone())))
    }

    /// Replace the live state's task input waits with `waits`; the same
    /// snapshot again changes nothing, so it stages no new revision.
    ///
    /// # Errors
    /// Returns a bounded reason when the writer broke or lost its lease.
    fn waits(&self, waits: &[InputWait]) -> Result<(), String> {
        self.change(|state| {
            if state.input_waits == waits {
                return Ok(false);
            }
            waits.clone_into(&mut state.input_waits);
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
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::Value;
    use vala_verify::blocks::Checkpoints as _;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Sha256Hex;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::{CardUid, ExecutionId};
    use wyrd_spec::verification::PublicationName;
    use wyrd_spec::verification::execution::Producer;
    use wyrd_spec::verification::execution::{
        ExecutedOutcome, Publication, PublicationContent, PublicationKind,
    };
    use wyrd_spec::verification::state::{ApprovalOccurrence, ExecutionState};
    use wyrd_spec::verification::{TaskId, VerificationVerdict};

    use tokio_util::sync::CancellationToken;

    use super::{
        Decision, PublicationAcceptance, PublicationBudget, PublicationCall, RunState, StateError,
        StateRow, approval_id,
    };
    use crate::components::gateway::recording::TableGate;
    use crate::scribe_outbox::{ScribeSink, ScribeTable};

    /// A fresh Card UID.
    ///
    /// # Panics
    /// Panics when a `UUIDv7` is not a Card UID.
    fn uid() -> CardUid {
        CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid")
    }

    /// A fresh execution's state, written through a Scribe that holds every
    /// revision until released.
    ///
    /// # Panics
    /// Panics when a fresh UUID is not a Card UID, or when called outside a
    /// Tokio runtime, where the outbox cannot spawn its writer.
    fn held_state() -> (RunState, Arc<TableGate>) {
        held_at(ExecutionState::fresh(), 0, CancellationToken::new())
    }

    /// A writer of `state`, accepted at `revision`, written through a Scribe
    /// that holds every revision until released, under the lease-loss token
    /// `lost`.
    ///
    /// # Panics
    /// Panics as [`held_state`] does.
    fn held_at(
        state: ExecutionState,
        revision: i64,
        lost: CancellationToken,
    ) -> (RunState, Arc<TableGate>) {
        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        (writing(outbox, state, revision, lost), scribe)
    }

    /// A writer of `state` at `revision` behind a held Scribe whose outbox
    /// charges `memory`.
    fn charged_at(
        memory: &wyrd_runtime::resources::ByteLedger,
        state: ExecutionState,
        revision: i64,
    ) -> (RunState, Arc<TableGate>) {
        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let outbox = ScribeSink::bounded_outbox(
            Some(crate::scribe_outbox::ScribeRoute::Local(
                Arc::clone(&scribe) as _,
                None,
            )),
            vala_bifrost_redux::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            ScribeSink::DEFAULT_LIMITS,
            None,
            Some(memory),
        );
        (
            writing(outbox, state, revision, CancellationToken::new()),
            scribe,
        )
    }

    /// A writer of `state` at `revision` staging on `outbox`, whose lease
    /// is lost with `lost`.
    fn writing(
        outbox: Arc<crate::scribe_outbox::ScribeOutbox>,
        state: ExecutionState,
        revision: i64,
        lost: CancellationToken,
    ) -> RunState {
        writing_on(&one_lane(), outbox, state, revision, lost)
    }

    /// Process workloads with one CPU lane.
    fn one_lane() -> wyrd_runtime::resources::WorkloadManager {
        wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            1 << 30,
            1 << 30,
        )
        .workloads()
        .clone()
    }

    /// A writer of `state` at `revision` staging on `outbox` and preparing
    /// on `workloads`' lanes, whose lease is lost with `lost`.
    fn writing_on(
        workloads: &wyrd_runtime::resources::WorkloadManager,
        outbox: Arc<crate::scribe_outbox::ScribeOutbox>,
        state: ExecutionState,
        revision: i64,
        lost: CancellationToken,
    ) -> RunState {
        let (verifier, subject) = (uid(), uid());
        let row = StateRow {
            execution_id: ExecutionId::new_v7(),
            identity: super::stand_in_identity(&verifier, &subject),
            verifier_uid: verifier,
            card_uid: subject,
            owner_card_uid: None,
            run_id: None,
            deployment_environment: None,
            attribution: Attribution::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalId::new(uuid::Uuid::now_v7()),
            ),
        };
        RunState::at(
            workloads.clone(),
            outbox,
            DataTenantId::new_v7(),
            row,
            tokio::time::Instant::now() + Duration::from_secs(30),
            lost,
            state,
            revision,
        )
    }

    /// A step's task ID.
    ///
    /// # Panics
    /// Panics when `name` is not a task ID.
    fn task(name: &str) -> TaskId {
        TaskId::new(name).expect("task id")
    }

    /// Waits until the held Scribe receives a revision.
    ///
    /// # Panics
    /// Panics when none arrives within ten seconds.
    async fn arrived(scribe: &TableGate) {
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("a revision reaches Scribe");
    }

    /// Whether polling `future` once leaves it pending.
    async fn pending<F: Future + Unpin>(future: &mut F) -> bool {
        tokio::time::timeout(Duration::ZERO, future).await.is_err()
    }

    /// Waits for `state`'s outcome of [`RunState::persisted`].
    ///
    /// # Panics
    /// Panics when it does not settle within ten seconds.
    async fn settled(state: &RunState) -> Result<(), StateError> {
        tokio::time::timeout(Duration::from_secs(10), state.persisted())
            .await
            .expect("persistence settles")
    }

    /// The text of every revision Scribe accepted, in order.
    fn revisions(scribe: &TableGate) -> Vec<String> {
        scribe
            .inner
            .received()
            .iter()
            .filter(|frame| frame.table == ScribeTable::ExecutionEvents.fqn())
            .map(|frame| String::from_utf8_lossy(&frame.ipc).into_owned())
            .collect()
    }

    /// Proves an approval occurrence keeps its id across attempts and that
    /// another step, fanout item, repeat iteration, or execution never shares
    /// it, including item zero against no fanout.
    ///
    /// # Panics
    /// Panics when two distinct occurrences share an id or one occurrence
    /// derives two.
    #[test]
    fn each_approval_occurrence_has_its_own_stable_id() {
        let execution = ExecutionId::new_v7();
        let at = |step: &str, item: Option<u32>, iteration: Option<u32>| ApprovalOccurrence {
            step: task(step),
            item,
            iteration,
            message: "Ship?".to_owned(),
        };
        let occurrences = [
            at("sign-off", None, None),
            at("sign-off", Some(0), None),
            at("sign-off", Some(1), None),
            at("sign-off", None, Some(0)),
            at("sign-off", Some(0), Some(1)),
            at("review", None, None),
        ];
        let ids: BTreeSet<_> = occurrences
            .iter()
            .map(|occurrence| approval_id(execution, occurrence))
            .collect();
        assert_eq!(
            ids.len(),
            occurrences.len(),
            "every occurrence has its own id"
        );
        assert_eq!(
            approval_id(execution, &occurrences[0]),
            approval_id(execution, &occurrences[0]),
            "an occurrence keeps its id across attempts"
        );
        assert_ne!(
            approval_id(execution, &occurrences[0]),
            approval_id(ExecutionId::new_v7(), &occurrences[0]),
            "another execution never shares an occurrence id"
        );
    }

    /// Proves checkpoint preparation is CPU work on the shared lanes: while
    /// every lane is held a dirty execution's revision waits to be prepared,
    /// and nothing reaches Scribe; once the lane frees, exactly one revision
    /// is prepared and accepted.
    ///
    /// # Panics
    /// Panics when preparation does not queue for the held lane, a revision
    /// reaches Scribe while it is held, or the revision is not accepted once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checkpoint_preparation_waits_for_a_shared_lane() {
        use wyrd_runtime::resources::Workload;
        let workloads = one_lane();
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let held = workloads.lanes().acquire(gateway.context()).await;
        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let state = writing_on(
            &workloads,
            outbox,
            ExecutionState::fresh(),
            0,
            CancellationToken::new(),
        );
        state
            .begin(&Producer::plain(&task("factual-check"), 1))
            .await
            .expect("recorded");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while workloads.lanes().waiting() < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "checkpoint preparation never queued for the held lane"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            revisions(&scribe).is_empty(),
            "nothing is prepared while every lane is held"
        );

        drop(held);
        arrived(&scribe).await;
        scribe.release.add_permits(1);
        settled(&state).await.expect("the revision is accepted");
        assert_eq!(revisions(&scribe).len(), 1, "one revision is prepared");
    }

    /// Proves an engine transition completes from memory while Scribe holds
    /// every revision.
    ///
    /// # Panics
    /// Panics when a transition waits for a persistence acknowledgement.
    #[tokio::test]
    async fn transitions_complete_while_persistence_is_held() {
        let (state, _scribe) = held_state();
        tokio::time::timeout(
            Duration::from_secs(1),
            state.begin(&Producer::plain(&task("factual-check"), 1)),
        )
        .await
        .expect("begin completes from memory")
        .expect("begin is recorded");
    }

    /// Proves siblings record progress from memory while a revision is held,
    /// their changes coalesce into the one next revision, and a cancelled
    /// persistence waiter neither retracts a change nor strands another.
    ///
    /// # Panics
    /// Panics when a step waits, the changes take more than two revisions,
    /// or persistence is reported before the last change is accepted.
    #[tokio::test]
    async fn held_changes_coalesce_into_the_next_revision() {
        let (state, scribe) = held_state();
        let names = ["factual-check", "sensitive-check", "tone-check"];
        state
            .begin(&Producer::plain(&task(names[0]), 1))
            .await
            .expect("recorded");
        arrived(&scribe).await;
        let mut cancelled = Box::pin(state.persisted());
        assert!(pending(&mut cancelled).await, "revision 1 is held");
        drop(cancelled);
        for name in &names[1..] {
            tokio::time::timeout(
                Duration::from_secs(1),
                state.begin(&Producer::plain(&task(name), 1)),
            )
            .await
            .expect("a sibling records while a revision is held")
            .expect("recorded");
        }
        assert_eq!(state.snapshot().invocations.len(), 3);

        let mut waiter = Box::pin(state.persisted());
        scribe.release.add_permits(1);
        arrived(&scribe).await;
        assert!(
            pending(&mut waiter).await,
            "revision 1 does not hold the siblings"
        );
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("persistence settles")
            .expect("revision 2 holds every change");

        let accepted = revisions(&scribe);
        assert_eq!(accepted.len(), 2, "three changes take two revisions");
        assert!(accepted[0].contains(names[0]) && !accepted[0].contains(names[1]));
        for name in names {
            assert!(accepted[1].contains(name), "{name} is in revision 2");
        }
    }

    /// Proves repeated terminal selections share one result identity,
    /// decided from memory, and one revision persists it.
    ///
    /// # Panics
    /// Panics when the identities differ or more than one revision is written.
    #[tokio::test]
    async fn duplicate_selections_share_one_result() {
        let (state, scribe) = held_state();
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let started = chrono::Utc::now();
        let first = state
            .select(outcome.clone().into(), started)
            .expect("selected");
        let second = state.select(outcome.into(), started).expect("selected");
        assert_eq!(first, second, "both share one selected result");
        scribe.release.add_permits(1);
        settled(&state).await.expect("the selection is accepted");
        assert_eq!(revisions(&scribe).len(), 1);
    }

    /// The live checkpoint, terminal record and delivery copy each own
    /// their buffers until the corresponding state or decision is dropped.
    ///
    /// # Panics
    /// Panics if an accepted output loses its charge or a clone leaks one.
    #[tokio::test]
    async fn queued_outputs_keep_their_charges_through_settlement() {
        use vala_verify::blocks::Retained;
        use wyrd_spec::verification::execution::{InvocationSettlement, StepResult, StepStatus};

        let (state, scribe) = held_state();
        let ledger = wyrd_runtime::resources::ByteLedger::new(4096);
        let producer = Producer::plain(&task("extract"), 1);
        let step = StepResult {
            id: task("extract"),
            status: StepStatus::Succeeded,
            output: Some(Value::String("x".repeat(128))),
            attempts: 1,
            duration_ms: 0,
            reason: None,
            provenance: None,
            tool_calls: Vec::new(),
        };
        state.begin(&producer).await.expect("begin");
        state
            .settle(
                &producer,
                Retained {
                    memory: Some(ledger.try_charge(128).expect("checkpoint")),
                    value: InvocationSettlement::Action {
                        result: Box::new(step.clone()),
                        sources: BTreeSet::new(),
                    },
                },
            )
            .await
            .expect("settle");
        let decision = state
            .select(
                Retained {
                    memory: Some(ledger.try_charge(128).expect("selection")),
                    value: ExecutedOutcome {
                        verdict: VerificationVerdict::Passed,
                        requirements: Vec::new(),
                        steps: vec![step],
                        evidence: BTreeMap::new(),
                    },
                },
                chrono::Utc::now(),
            )
            .expect("selected");
        scribe.release.add_permits(3);
        settled(&state).await.expect("accepted");
        assert_eq!(ledger.used(), 384);
        drop(decision);
        assert_eq!(ledger.used(), 256);
        drop(state);
        charged(&ledger, 0).await;
    }

    /// Proves a recorded failure is the execution's one decision: a later
    /// selection and a later failure both answer it and record nothing.
    ///
    /// # Panics
    /// Panics when a later decision supersedes the failure or is recorded.
    #[tokio::test]
    async fn a_recorded_failure_is_never_superseded() {
        let (state, scribe) = held_state();
        scribe.release.add_permits(1);
        let error = |code: &str| wyrd_spec::verification::VerificationError {
            code: code.to_owned(),
            message: code.to_owned(),
        };
        let failed = state
            .fail(
                wyrd_spec::verification::VerificationExecutionStatus::Errored,
                &error("engine"),
            )
            .expect("the failure is recorded");
        assert!(matches!(failed, Decision::Failed(_)));
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let selected = state
            .select(outcome.into(), chrono::Utc::now())
            .expect("the decision reads");
        let refailed = state
            .fail(
                wyrd_spec::verification::VerificationExecutionStatus::TimedOut,
                &error("later"),
            )
            .expect("the decision reads");
        assert_eq!((&selected, &refailed), (&failed, &failed));
        assert!(state.snapshot().terminal.is_none());
        settled(&state).await.expect("the failure is accepted");
        assert_eq!(revisions(&scribe).len(), 1);
    }

    /// Proves task input waits are the engine's latest snapshot: the same
    /// snapshot stages no new revision, consumed evidence leaves every task
    /// and drops a task left waiting for nothing, a terminal decision clears
    /// them, and a writer that lost its lease changes nothing.
    ///
    /// # Panics
    /// Panics when a repeated snapshot stages a revision, consumption or a
    /// decision leaves the wrong waits, or a stale writer records one.
    #[tokio::test]
    async fn input_waits_follow_the_snapshot_consumption_and_decision() {
        use wyrd_spec::ids::{EvidenceId, SlotName};
        use wyrd_spec::verification::execution::InputWait;
        let wait = |name: &str, slots: &[&str]| InputWait {
            task_id: task(name),
            slots: slots
                .iter()
                .map(|slot| SlotName::new(*slot).expect("slot"))
                .collect(),
        };
        let (state, scribe) = held_state();
        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        let snapshot = vec![wait("green", &["ci"]), wait("read-ci", &["ci", "later"])];
        state.waits(&snapshot).expect("recorded");
        settled(&state).await.expect("the snapshot is accepted");
        state.waits(&snapshot).expect("recorded again");
        settled(&state).await.expect("nothing new to accept");
        assert_eq!(
            revisions(&scribe).len(),
            1,
            "the same snapshot stages nothing"
        );
        assert_eq!(state.snapshot().input_waits, snapshot);

        state
            .accept_evidence(&SlotName::new("ci").expect("slot"), EvidenceId::new_v7())
            .expect("accepted");
        assert_eq!(
            state.snapshot().input_waits,
            vec![wait("read-ci", &["later"])]
        );
        settled(&state).await.expect("the consumption is accepted");
        assert_eq!(revisions(&scribe).len(), 2);

        let error = wyrd_spec::verification::VerificationError {
            code: "cancelled".to_owned(),
            message: "cancelled".to_owned(),
        };
        state
            .fail(
                wyrd_spec::verification::VerificationExecutionStatus::Cancelled,
                &error,
            )
            .expect("decided");
        assert!(state.snapshot().input_waits.is_empty());

        let lost = CancellationToken::new();
        let (stale, _scribe) = held_at(ExecutionState::fresh(), 0, lost.clone());
        lost.cancel();
        assert!(stale.waits(&snapshot).is_err());
        assert!(stale.snapshot().input_waits.is_empty());
    }

    /// Proves a refused revision breaks a queued writer: its persistence
    /// waiter fails and its later changes are refused.
    ///
    /// # Panics
    /// Panics when the writer keeps accepting changes or reports persistence.
    #[tokio::test]
    async fn a_refused_revision_breaks_a_queued_writer() {
        let (state, scribe) = held_at(ExecutionState::fresh(), 0, CancellationToken::new());
        scribe
            .inner
            .refuse_next(vala_bifrost_redux::contracts::ScribeError::BatchConflict);
        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        state
            .begin(&Producer::plain(&task("factual-check"), 1))
            .await
            .expect("recorded in memory");
        assert!(matches!(settled(&state).await, Err(StateError::Stale)));
        assert!(
            state
                .begin(&Producer::plain(&task("sensitive-check"), 1))
                .await
                .is_err()
        );
        assert!(revisions(&scribe).is_empty());
    }

    /// Proves a lost lease ends a queued writer's held revision and refuses
    /// every later change, decision, and publication.
    ///
    /// # Panics
    /// Panics when the lost writer still records or reports persistence.
    #[tokio::test]
    async fn a_lost_lease_stops_a_queued_writer() {
        let lost = CancellationToken::new();
        let (state, scribe) = held_at(ExecutionState::fresh(), 0, lost.clone());
        state
            .begin(&Producer::plain(&task("factual-check"), 1))
            .await
            .expect("recorded in memory");
        arrived(&scribe).await;
        lost.cancel();
        assert!(matches!(settled(&state).await, Err(StateError::Stale)));
        assert!(
            state
                .begin(&Producer::plain(&task("sensitive-check"), 1))
                .await
                .is_err()
        );
        let error = wyrd_spec::verification::VerificationError {
            code: "engine".to_owned(),
            message: "engine".to_owned(),
        };
        assert!(matches!(
            state.fail(
                wyrd_spec::verification::VerificationExecutionStatus::Errored,
                &error
            ),
            Err(StateError::Stale)
        ));
        assert_eq!(
            publish(&state, ("draft", 1), "p1", "a", serde_json::json!(1)),
            PublicationAcceptance::StaleLease
        );
        assert_eq!(state.snapshot().invocations.len(), 1);
    }

    /// Accept JSON `value` under `name` for provider call `call` of `task`'s
    /// `attempt` into `state`.
    ///
    /// # Panics
    /// Panics when `name` is invalid or `value` does not serialize.
    fn publish(
        state: &RunState,
        (task_id, attempt): (&str, u32),
        call: &str,
        name: &str,
        value: Value,
    ) -> PublicationAcceptance {
        let arguments = serde_json::json!({ "name": name, "value": value });
        let publication = Publication {
            name: PublicationName::new(name).expect("name"),
            producer: Producer {
                step_id: task(task_id),
                item_index: None,
                iteration_index: None,
                attempt,
            },
            content: PublicationContent::Json { value },
        };
        state.accept_publication(
            PublicationCall {
                publication: &publication,
                call_id: call,
                arguments: &Sha256Hex::digest(
                    &serde_jcs::to_vec(&arguments).expect("arguments serialize"),
                ),
                objects: &[],
                retained_bytes: 1,
            },
            PublicationBudget {
                max_count: 16,
                max_bytes: 1024,
            },
        )
    }

    /// Proves one provider call keeps the one name and arguments it was
    /// accepted with, live and in a state restored from its accepted
    /// revision: its identical replay answers the original receipt, the same
    /// call under another name or with another value conflicts, another call
    /// cannot take the name, a fresh attempt may, and nothing else is kept.
    ///
    /// # Panics
    /// Panics when a call acquires a second name or value, or a fresh
    /// attempt cannot reuse the name.
    #[tokio::test]
    async fn a_call_keeps_its_original_publication() {
        let (live, scribe) = held_state();
        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        let draft = ("draft", 1);
        assert_eq!(
            publish(&live, draft, "p1", "a", serde_json::json!(1)),
            PublicationAcceptance::Accepted
        );
        assert_eq!(
            publish(&live, draft, "p1", "b", serde_json::json!(1)),
            PublicationAcceptance::Conflict,
            "a live call cannot take a second name"
        );
        let (restored, scribe) = held_at(live.snapshot(), 1, CancellationToken::new());
        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        for (call, name, value, expected) in [
            (
                "p1",
                "a",
                1,
                PublicationAcceptance::Replayed(PublicationKind::Json),
            ),
            ("p1", "b", 1, PublicationAcceptance::Conflict),
            ("p1", "a", 2, PublicationAcceptance::Conflict),
            ("p2", "a", 1, PublicationAcceptance::Conflict),
        ] {
            assert_eq!(
                publish(&restored, draft, call, name, serde_json::json!(value)),
                expected,
                "{call} {name} {value}"
            );
        }
        assert_eq!(
            publish(&restored, ("draft", 2), "p1", "a", serde_json::json!(3)),
            PublicationAcceptance::Accepted,
            "a fresh attempt may reuse the name and call ID"
        );
        let kept: Vec<(u32, String, Value)> = restored
            .snapshot()
            .publications
            .into_iter()
            .map(|accepted| {
                let PublicationContent::Json { value } = accepted.publication.content else {
                    panic!("only JSON was published");
                };
                (
                    accepted.publication.producer.attempt,
                    accepted.publication.name.as_str().to_owned(),
                    value,
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                (1, "a".to_owned(), serde_json::json!(1)),
                (2, "a".to_owned(), serde_json::json!(3)),
            ]
        );
    }

    /// Waits until `memory` holds `bytes`.
    ///
    /// # Panics
    /// Panics when it does not within ten seconds.
    async fn charged(memory: &wyrd_runtime::resources::ByteLedger, bytes: u64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = memory.changed();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if memory.used() == bytes {
                    return;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("memory holds {} bytes, not {bytes}", memory.used()));
    }

    /// Proves only a staged revision is charged, by the row it was
    /// prepared as, until Scribe accepts it: the live state, its reads, and
    /// its terminal decisions are small graphs left to aggregate pressure,
    /// so no traversal sizes them.
    ///
    /// # Panics
    /// Panics when the live state, a read, or a decision is charged, or a
    /// staged revision is charged other than its prepared row.
    #[tokio::test]
    async fn only_a_staged_revision_is_charged_its_prepared_row() {
        let memory = wyrd_runtime::resources::ByteLedger::new(1 << 30);
        let mut recovered = ExecutionState::fresh();
        recovered.waiting = (0..64)
            .map(|at| wyrd_spec::ids::SlotName::new(format!("slot_{at}")).expect("slot"))
            .collect();
        let (state, scribe) = charged_at(&memory, recovered, 1);
        assert_eq!(memory.used(), 0, "the live state is not charged");

        state
            .begin(&Producer::plain(&task("factual"), 1))
            .await
            .expect("recorded");
        arrived(&scribe).await;
        let row = u64::try_from(
            super::Checkpoint::new(2, &state.snapshot(), Arc::clone(&state.writer.row))
                .expect("the revision prepares")
                .row()
                .owned_bytes(),
        )
        .expect("a row size fits");
        assert!(row > 0, "a prepared row owns its values");
        assert_eq!(
            memory.used(),
            row,
            "a staged revision weighs its prepared row"
        );
        let read = state.publications(&task("factual"));
        assert!(read.is_empty());
        assert_eq!(memory.used(), row, "a read is not charged");
        drop(read);

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settled(&state).await.expect("accepted");
        charged(&memory, 0).await;
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let selected = state
            .select(outcome.into(), chrono::Utc::now())
            .expect("selected");
        settled(&state).await.expect("the selection is accepted");
        charged(&memory, 0).await;
        assert_eq!(
            state.decision(),
            Some(selected),
            "a later read is the same decision"
        );
        assert_eq!(memory.used(), 0, "a decision is not charged");
    }

    /// Recording hosted Agent session turns updates the live state, prunes
    /// superseded turns on compaction checkpoints, persists through the
    /// background flusher, and refuses writes once the writer's lease is lost.
    ///
    /// # Panics
    /// Panics when turns are not recorded, pruned, persisted, or fenced after
    /// lease loss.
    #[tokio::test]
    async fn agent_session_turns_persist_prune_and_fence_on_lease_loss() {
        let lost = CancellationToken::new();
        let (state, scribe) = held_at(ExecutionState::fresh(), 0, lost.clone());
        let session_id = "tenant:exec:step:inspect:-:-";

        state
            .record_agent_session_turn(
                session_id,
                serde_json::json!({ "role": "user", "content": "turn 1" }),
            )
            .expect("turn 1 records");
        state
            .record_agent_session_turn(
                session_id,
                serde_json::json!({
                    "role": "assistant",
                    "content": "compacted",
                    "compaction": { "method": "summary" }
                }),
            )
            .expect("checkpoint records");
        state
            .record_agent_session_turn(
                session_id,
                serde_json::json!({ "role": "assistant", "content": "after" }),
            )
            .expect("post-checkpoint turn records");

        let turns = state.agent_session_turns(session_id, 10);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["content"], "compacted");
        assert_eq!(turns[1]["content"], "after");
        let trailing = state.agent_session_turns(session_id, 1);
        assert_eq!(trailing.len(), 1);
        assert_eq!(trailing[0]["content"], "after");
        assert!(state.agent_session_turns(session_id, 0).is_empty());

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settled(&state)
            .await
            .expect("compacted session revision persists");

        lost.cancel();
        let err = state
            .record_agent_session_turn(
                session_id,
                serde_json::json!({ "role": "assistant", "content": "stale-write" }),
            )
            .expect_err("lease-lost writer must refuse session turn writes");
        assert!(matches!(err, StateError::Stale));
        assert_eq!(
            state.agent_session_turns(session_id, 10).len(),
            2,
            "refused stale write must not mutate live state"
        );
    }
}
