//! How a claimed execution's changes become recoverable.
//!
//! A [`ClaimRecording`] is the protocol a claim persists and recovers its
//! state with, chosen by the type its host records through. There are two.
//! Every [`VerificationRecording`] stores whole checkpoints, and the newest
//! readable one is recovered. [`SelectedProgress`] stores only new facts:
//! recording a batch keeps its bytes, and the queue's conditional advance of
//! one [`Pointer`] is what selects it. A claim given that pointer resumes
//! exactly the history it ends or nothing.
//!
//! The host's part of the second is IO alone: [`HistoryRecording`] stores
//! and returns frames, [`HistoryQueue`] activates an execution, and
//! [`HistoryLease`] applies and reports one row's pointer. This module makes
//! every decision between them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;
use vala_verify_eval::Retained;
use vala_verify_history::{
    Admission, Candidate, Chain, Fact, Facts, HeldFrame, History, HistoryError, HistoryKey,
    HistoryReader, Pointer,
};
use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerRefusal};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::{InputDeclaration, Producer};
use wyrd_spec::verification::state::ExecutionState;

use crate::account::{HistoryAccount, Need, Reserved};
use crate::state::{CheckpointRecord, StateError, StateRow};
use crate::{ClaimFacts, ClaimHost, VerificationQueue, VerificationRecording};

/// First wait before an uncertain append or selection is tried again.
const RETRY_INITIAL: Duration = Duration::from_millis(50);
/// Longest wait between those tries.
const RETRY_MAX: Duration = Duration::from_secs(5);

/// The changes a live state made since its last frozen revision, as its
/// protocol needs them.
///
/// A protocol whose record is limited refuses what does not fit; the live
/// state then stays as it was. The defaults are those of one that is not.
pub trait Captured: Send + 'static {
    /// Everything captured since the last frozen revision.
    type Batch: Send;

    /// Whether what an execution records is limited.
    const LIMITED: bool = false;

    /// Keep `fact`, which the live state applies next, and return whether it
    /// fits.
    fn capture(&mut self, _fact: &Fact<'_>) -> bool {
        true
    }

    /// Keep the terminal decision `fact` and return whether it fits.
    fn close(&mut self, _fact: &Fact<'_>) -> bool {
        true
    }

    /// Account for what an outcome repeats of `spec`, which is about to run.
    fn declare(&mut self, _spec: &VerifierSpec) {}

    /// Account for `evidence` the outcome holds beyond the declared inputs,
    /// what `producer` read once it returned or everything before anything
    /// ran, and return whether there was room for it.
    fn evidence(
        &mut self,
        _producer: Option<&Producer>,
        _evidence: &BTreeMap<SlotName, InputDeclaration>,
    ) -> bool {
        true
    }

    /// Whether the attempt whose turns `session` holds may make another
    /// model call, whose turn is then recorded.
    fn admits_turn(&mut self, _session: &str) -> bool {
        true
    }

    /// The memory of one more copy of `item`, which the live state holds and
    /// must hand out; `None` when copies are charged otherwise.
    fn copied(&self, _item: &impl Serialize) -> Option<ByteCharge> {
        None
    }

    /// The memory of the two copies a restored run makes of `item`, before
    /// it makes them; `None` when copies are charged otherwise.
    ///
    /// # Errors
    /// Returns the ledger's refusal, which charges nothing.
    fn restored(&self, _item: &impl Serialize) -> Result<Option<ByteCharge>, LedgerRefusal> {
        Ok(None)
    }

    /// Keep room for `need`, whose attempt is already recorded as `sequence`
    /// if there is one.
    fn reserve(&mut self, _need: &Need, _sequence: Option<i64>) -> Reserved {
        Reserved::Room(0)
    }

    /// Give back what the room `id` did not use.
    fn release(&mut self, _id: u64) {}

    /// Whether something did not fit, so only a failure can still be
    /// recorded.
    fn exhausted(&self) -> bool {
        false
    }

    /// Take the batch the next revision freezes.
    fn take(&mut self) -> Self::Batch;
}

/// Nothing: a whole checkpoint is copied from the state itself.
impl Captured for () {
    type Batch = ();

    /// Nothing to take.
    fn take(&mut self) {}
}

/// New facts within a history's limits.
impl Captured for HistoryAccount {
    type Batch = Facts;

    const LIMITED: bool = true;

    /// Encode the fact into the next batch, if it fits.
    fn capture(&mut self, fact: &Fact<'_>) -> bool {
        Self::capture(self, fact)
    }

    /// Encode the decision into the next batch, if it fits.
    fn close(&mut self, fact: &Fact<'_>) -> bool {
        Self::close(self, fact)
    }

    /// Owe the outcome's copy of the declarations.
    fn declare(&mut self, spec: &VerifierSpec) {
        Self::declare(self, spec);
    }

    /// The account's own answer.
    fn evidence(
        &mut self,
        producer: Option<&Producer>,
        evidence: &BTreeMap<SlotName, InputDeclaration>,
    ) -> bool {
        Self::evidence(self, producer, evidence)
    }

    /// The account's own answer.
    fn admits_turn(&mut self, session: &str) -> bool {
        Self::admits_turn(self, session)
    }

    /// Charged even past the ledger's limit: the decision is already made.
    fn copied(&self, item: &impl Serialize) -> Option<ByteCharge> {
        Some(self.ledger().charge_infallible(Self::decoded(item)))
    }

    /// Charged only when it fits.
    ///
    /// # Errors
    /// Returns the ledger's refusal.
    fn restored(&self, item: &impl Serialize) -> Result<Option<ByteCharge>, LedgerRefusal> {
        let copies = Self::decoded(item).saturating_mul(2);
        self.ledger().try_charge(copies).map(Some)
    }

    /// The account's own answer.
    fn reserve(&mut self, need: &Need, sequence: Option<i64>) -> Reserved {
        Self::reserve(self, need, sequence)
    }

    /// Release the room.
    fn release(&mut self, id: u64) {
        Self::release(self, id);
    }

    /// The account's own answer.
    fn exhausted(&self) -> bool {
        Self::exhausted(self)
    }

    /// The pending facts, which the account counts as recorded.
    fn take(&mut self) -> Facts {
        self.freeze()
    }
}

/// An execution's accepted progress, as a claim resumes it.
pub struct Recovered<W: ClaimRecording> {
    /// Where the next revision continues.
    pub position: W::Position,
    /// The accepted state.
    pub state: ExecutionState,
    /// What the execution was admitted with, when its recording holds it.
    pub origin: W::Origin,
    /// The charge of the recovered buffers, held as long as the state.
    pub memory: Option<ByteCharge>,
}

/// The protocol one claim persists and recovers its state with.
///
/// Hosts do not implement it: they record as a [`VerificationRecording`], or
/// wrap one that is a [`HistoryRecording`] in [`SelectedProgress`].
pub trait ClaimRecording: Send + Sync + Sized + 'static {
    /// What [`ClaimHost::stored_state`] reads.
    type Stored: Send;
    /// What the execution was admitted with.
    type Origin: Send + Sync + Serialize;
    /// The accepted end of the execution's progress.
    type Position: std::fmt::Debug + Copy + Send;
    /// Changes not yet frozen.
    type Captured: Captured;
    /// Capacity for one revision, released when dropped unused.
    type Reservation: Send;
    /// One frozen revision; at most one exists per claim.
    type Frozen: Send;
    /// One claimed execution's built result, or nothing when its progress
    /// already records it.
    type Result: Send;

    /// The accepted progress of the execution `facts` claims, read from
    /// `host` as `system`. `cards` are the exact Verifier and subject the
    /// claim would run, or `None` when its target cannot run.
    ///
    /// # Errors
    /// Returns the [`StateError`] that keeps the claim from resuming.
    fn recover<H: ClaimHost<Recording = Self>>(
        &self,
        host: &H,
        facts: &ClaimFacts<'_>,
        system: PrincipalId,
        cards: Option<(&CardRef, &CardRef)>,
    ) -> impl Future<Output = Result<Recovered<Self>, StateError>> + Send;

    /// The capture of a new writer that resumes `state`, accepted at
    /// `position`.
    fn captured(&self, position: &Self::Position, state: &ExecutionState) -> Self::Captured;

    /// Wait for capacity for one revision.
    fn reserve(&self) -> impl Future<Output = Self::Reservation> + Send;

    /// Freeze everything `captured` as the revision after `position`; called
    /// under the state's lock. `state` copies the live state.
    fn freeze(
        &self,
        tenant: DataTenantId,
        row: &Arc<StateRow>,
        position: Self::Position,
        captured: <Self::Captured as Captured>::Batch,
        state: impl FnOnce() -> Retained<ExecutionState>,
    ) -> Self::Frozen;

    /// Record `frozen` and return where it ends once it is the execution's
    /// accepted progress and this claim may continue from it; `None` stops
    /// the writer.
    fn persist(
        &self,
        reservation: Self::Reservation,
        frozen: Self::Frozen,
    ) -> impl Future<Output = Option<Self::Position>> + Send;

    /// Record `result` durably, as [`VerificationRecording::record_result`]
    /// does, and return whether it was. A protocol whose accepted progress
    /// already holds the result has nothing to wait for.
    fn deliver(
        &self,
        tenant: DataTenantId,
        result: Self::Result,
    ) -> impl Future<Output = bool> + Send;
}

/// Whole checkpoints: each revision is the complete state, and the host's
/// first accepted content of a revision is its state.
impl<W: VerificationRecording + 'static> ClaimRecording for W {
    type Stored = Option<(i64, Value)>;
    type Origin = ();
    type Position = i64;
    type Captured = ();
    type Reservation = W::CheckpointReservation;
    type Frozen = CheckpointRecord;
    type Result = <W as VerificationRecording>::Result;

    /// The newest accepted checkpoint; fresh at revision 0 when no earlier
    /// claim leased the execution, which reads nothing, or when none was
    /// accepted. Checking the target's Cards is left to the host.
    ///
    /// # Errors
    /// Returns the host's own [`StateError`], and
    /// [`StateError::Incompatible`] for a revision in another format.
    async fn recover<H: ClaimHost<Recording = Self>>(
        &self,
        host: &H,
        facts: &ClaimFacts<'_>,
        system: PrincipalId,
        _cards: Option<(&CardRef, &CardRef)>,
    ) -> Result<Recovered<Self>, StateError> {
        let newest = if facts.claimed_before {
            host.stored_state(system).await?
        } else {
            None
        };
        let (position, state) = vala_verify_history::restore(newest)?;
        Ok(Recovered {
            position,
            state,
            origin: (),
            memory: None,
        })
    }

    /// Nothing to capture.
    fn captured(&self, _position: &i64, _state: &ExecutionState) {}

    /// The host's own capacity.
    fn reserve(&self) -> impl Future<Output = Self::Reservation> + Send {
        self.reserve_checkpoint()
    }

    /// The whole state, copied.
    fn freeze(
        &self,
        tenant: DataTenantId,
        row: &Arc<StateRow>,
        position: i64,
        (): (),
        state: impl FnOnce() -> Retained<ExecutionState>,
    ) -> CheckpointRecord {
        CheckpointRecord {
            tenant,
            row: Arc::clone(row),
            revision: position + 1,
            state: state(),
        }
    }

    /// The host's one write, which also accepts it.
    async fn persist(
        &self,
        reservation: Self::Reservation,
        frozen: CheckpointRecord,
    ) -> Option<i64> {
        let revision = frozen.revision;
        self.record_checkpoint(reservation, frozen)
            .await
            .then_some(revision)
    }

    /// The host's own delivery.
    fn deliver(
        &self,
        tenant: DataTenantId,
        result: Self::Result,
    ) -> impl Future<Output = bool> + Send {
        self.record_result(tenant, result)
    }
}

/// One attempt to record a candidate's frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Append {
    /// The frames storage acknowledged, by [`Frame::id`]. A frame absent
    /// here may or may not be stored.
    Acknowledged(Vec<Uuid>),
    /// Storage will never accept the candidate.
    Refused,
}

/// Storage of incremental histories. It stores and returns bytes and judges
/// none of them.
pub trait HistoryRecording: VerificationRecording<CheckpointReservation: Sync> + 'static {
    /// One read of an execution's frames.
    type Frames: HistoryFrames;
    /// What the host stores beside every frame of one execution, such as whose
    /// reads may reach it. It is handed back unread and never digested.
    type Owner: Send + Sync + 'static;

    /// The process ledger history buffers are charged to.
    fn ledger(&self) -> &ByteLedger;

    /// Stage revision zero for `owner` on the capacity `reservation` holds,
    /// calling `acknowledged` with the [`Frame::id`] of each frame once that
    /// frame is durable. Dropping `acknowledged` abandons the submission.
    ///
    /// # Errors
    /// Returns the host's refusal, with no frame staged and `acknowledged`
    /// dropped, when there is no capacity for every frame or one cannot be
    /// stored.
    fn stage_history(
        &self,
        reservation: Self::InputReservation,
        owner: &Self::Owner,
        input: Candidate,
        acknowledged: impl FnMut(Uuid) + Send + 'static,
    ) -> Result<(), WyrdError>;

    /// Store every frame of `candidate` once for `owner` under its
    /// [`Frame::id`] and return what was acknowledged. A retry offers the identical frames.
    fn append(
        &self,
        reservation: &Self::CheckpointReservation,
        owner: &Self::Owner,
        candidate: &Candidate,
    ) -> impl Future<Output = Append> + Send;
}

/// One execution's stored frames, newest revision first and in any order
/// within a revision, duplicates and siblings included.
pub trait HistoryFrames: Send {
    /// The next frame, charged until it is dropped; `None` only once the whole
    /// read succeeded.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when the read fails or ends early.
    fn next(&mut self) -> impl Future<Output = Result<Option<HeldFrame>, StateError>> + Send;
}

/// The history of `key` that `selected` ends, read from `frames` and charged
/// to `ledger`. Recovery and inspection both read through here, so neither
/// folds anything unless the whole read succeeded.
///
/// # Errors
/// Returns the read's own [`StateError`], which discards every frame it had
/// returned, and the one each [`HistoryError`] maps to.
pub async fn read_history(
    mut frames: impl HistoryFrames,
    ledger: &ByteLedger,
    key: HistoryKey,
    selected: Pointer,
) -> Result<History, StateError> {
    let mut reader = HistoryReader::new(ledger, &[(key, selected)])?;
    while let Some(frame) = frames.next().await? {
        reader.take(frame);
    }
    let missing = HistoryError::Missing {
        revision: selected.revision,
    };
    let (_, history) = reader.finish().next().ok_or(missing)?;
    Ok(history?)
}

/// A queue whose rows carry the selected end of their execution's history.
pub trait HistoryQueue: VerificationQueue {
    /// Hand `admission` to the queue as [`VerificationQueue::admit`] does,
    /// as the execution `key` whose selected progress is `input`, its
    /// revision zero.
    fn activate(
        reservation: Self::Reservation,
        key: HistoryKey,
        input: Pointer,
        admission: Self::Admission,
    );
}

/// One conditional advance of an execution's selected progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// The execution.
    key: HistoryKey,
    /// The pair the row must hold.
    previous: Pointer,
    /// The pair it holds afterwards.
    next: Pointer,
}

impl Selection {
    /// The execution whose row changes.
    #[must_use]
    pub const fn key(&self) -> HistoryKey {
        self.key
    }

    /// The exact revision and digest the row must hold.
    #[must_use]
    pub const fn previous(&self) -> Pointer {
        self.previous
    }

    /// The revision, one later, and digest to store.
    #[must_use]
    pub const fn next(&self) -> Pointer {
        self.next
    }
}

/// One observation of a claimed row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// Whether the lease still holds the running execution, unexpired.
    pub owned: bool,
    /// The row's selected pair.
    pub selected: Pointer,
}

/// One claim's access to its queue row.
pub trait HistoryLease: Send + Sync + 'static {
    /// Why a reply was not received.
    type Error: Display + Send;

    /// In one transaction, advance the row to `selection`'s next pair if
    /// this lease holds its running execution unexpired and the row holds
    /// exactly the previous pair, and return whether it did.
    ///
    /// # Errors
    /// Returns the host's failure when whether it applied is unknown.
    fn select(
        &self,
        selection: &Selection,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Read ownership and the selected pair together; `None` when the row is
    /// gone.
    ///
    /// # Errors
    /// Returns the host's failure when the read did not complete.
    fn observe(&self) -> impl Future<Output = Result<Option<Observed>, Self::Error>> + Send;
}

/// Incremental progress over the recording `W`, advanced under the lease
/// `L` from the pointer the claim was taken with.
pub struct SelectedProgress<W: HistoryRecording, L> {
    /// Stores the frames.
    recording: W,
    /// What is stored beside each frame.
    owner: W::Owner,
    /// Selects under this claim's lease.
    lease: L,
    /// The execution the lease holds.
    key: HistoryKey,
    /// The pair the claim found selected.
    selected: Pointer,
}

impl<W: HistoryRecording, L: HistoryLease> SelectedProgress<W, L> {
    /// The progress of the execution `key` that `lease` holds, which its
    /// claim found at `selected`, stored for `owner`.
    pub const fn new(
        recording: W,
        owner: W::Owner,
        lease: L,
        key: HistoryKey,
        selected: Pointer,
    ) -> Self {
        Self {
            recording,
            owner,
            lease,
            key,
            selected,
        }
    }

    /// Record `candidate` until every frame of it is acknowledged, and
    /// return whether it was.
    ///
    /// An uncertain attempt is repeated with the identical frames, but only
    /// while the lease still holds `previous`.
    async fn append(
        &self,
        reservation: &W::CheckpointReservation,
        candidate: &Candidate,
        previous: Pointer,
    ) -> bool {
        let mut unacknowledged: BTreeSet<_> = candidate.frames().map(|frame| frame.id()).collect();
        let mut pause = RETRY_INITIAL;
        loop {
            match self
                .recording
                .append(reservation, &self.owner, candidate)
                .await
            {
                Append::Acknowledged(frames) => {
                    for frame in frames {
                        unacknowledged.remove(&frame);
                    }
                }
                Append::Refused => return false,
            }
            if unacknowledged.is_empty() {
                return true;
            }
            backoff(&mut pause).await;
            let held = Observed {
                owned: true,
                selected: previous,
            };
            if self.observe().await != Some(held) {
                return false;
            }
        }
    }

    /// Advance the row by `selection` and return whether it is selected and
    /// this claim still owns it.
    ///
    /// Anything but a reply that it applied is reconciled against ownership
    /// and the pair together: the successor proves it applied, the owned
    /// predecessor permits another try, and everything else stops the claim.
    async fn select(&self, selection: &Selection) -> bool {
        let mut pause = RETRY_INITIAL;
        loop {
            match self.lease.select(selection).await {
                Ok(true) => return true,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(execution_id = %selection.key.execution, %error, "whether progress was selected is unknown");
                }
            }
            match self.observe().await {
                Some(row) if row.selected == selection.next => {
                    if !row.owned {
                        tracing::info!(execution_id = %selection.key.execution, "progress was selected, and another claim continues it");
                    }
                    return row.owned;
                }
                Some(row) if row.owned && row.selected == selection.previous => {}
                _ => return false,
            }
            backoff(&mut pause).await;
        }
    }

    /// The claimed row, reading again until a read completes. The writer
    /// drops the wait when its lease is lost.
    async fn observe(&self) -> Option<Observed> {
        let mut pause = RETRY_INITIAL;
        loop {
            match self.lease.observe().await {
                Ok(row) => return row,
                Err(error) => {
                    tracing::warn!(%error, "the claimed execution's row cannot be read");
                }
            }
            backoff(&mut pause).await;
        }
    }
}

/// Wait `pause`, then double it up to [`RETRY_MAX`].
async fn backoff(pause: &mut Duration) {
    tokio::time::sleep(*pause).await;
    *pause = (*pause * 2).min(RETRY_MAX);
}

impl<W: HistoryRecording, L: HistoryLease> ClaimRecording for SelectedProgress<W, L> {
    type Stored = W::Frames;
    type Origin = Admission;
    type Position = Chain;
    type Captured = HistoryAccount;
    type Reservation = W::CheckpointReservation;
    type Frozen = (Chain, Facts);
    type Result = ();

    /// The state the claim's pointer selects, read on every claim because
    /// revision zero holds the input. The admission it verifies must name the
    /// target's exact Verifier and subject, so no other Card continues it.
    ///
    /// # Errors
    /// Returns the host's own [`StateError`], those of [`read_history`], and
    /// [`StateError::Mismatched`] for another Verifier or subject.
    async fn recover<H: ClaimHost<Recording = Self>>(
        &self,
        host: &H,
        _facts: &ClaimFacts<'_>,
        system: PrincipalId,
        cards: Option<(&CardRef, &CardRef)>,
    ) -> Result<Recovered<Self>, StateError> {
        let frames = host.stored_state(system).await?;
        let history =
            read_history(frames, self.recording.ledger(), self.key, self.selected).await?;
        let admitted = &history.admission.identity;
        if cards.is_some_and(|cards| cards != (&admitted.verifier, &admitted.subject)) {
            return Err(StateError::Mismatched);
        }
        Ok(Recovered {
            position: history.chain,
            state: history.state,
            origin: history.admission,
            memory: Some(history.memory),
        })
    }

    /// No pending facts beside everything the selected history holds,
    /// charging later ones to the recording's ledger.
    fn captured(&self, position: &Chain, state: &ExecutionState) -> HistoryAccount {
        HistoryAccount::new(self.recording.ledger(), position.extent(), state)
    }

    /// The host's own capacity.
    fn reserve(&self) -> impl Future<Output = Self::Reservation> + Send {
        self.recording.reserve_checkpoint()
    }

    /// Only the captured facts; the live state is not copied.
    fn freeze(
        &self,
        _tenant: DataTenantId,
        _row: &Arc<StateRow>,
        position: Chain,
        captured: Facts,
        _state: impl FnOnce() -> Retained<ExecutionState>,
    ) -> (Chain, Facts) {
        (position, captured)
    }

    /// Record the batch, then select it once every frame is acknowledged.
    async fn persist(
        &self,
        reservation: Self::Reservation,
        (chain, facts): (Chain, Facts),
    ) -> Option<Chain> {
        let candidate = chain
            .next(facts)
            .inspect_err(|error| {
                tracing::error!(execution_id = %chain.key().execution, %error, "progress cannot be recorded");
            })
            .ok()?;
        let next = candidate.chain();
        let selection = Selection {
            key: chain.key(),
            previous: chain.selected(),
            next: next.selected(),
        };
        if !self
            .append(&reservation, &candidate, selection.previous)
            .await
        {
            return None;
        }
        drop((candidate, reservation));
        self.select(&selection).await.then_some(next)
    }

    /// Nothing is left to record: the selected history already holds the
    /// result durably, and settling it is what publishes it.
    fn deliver(&self, _tenant: DataTenantId, (): ()) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
}

#[cfg(test)]
pub(crate) mod tests;
