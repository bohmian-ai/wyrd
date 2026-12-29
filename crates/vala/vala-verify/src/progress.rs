//! How a claimed execution's changes become recoverable.
//!
//! [`SelectedProgress`] stores only new facts: recording a batch keeps its
//! bytes, and the queue's conditional advance of one [`Pointer`] is what
//! selects it. A claim given that pointer resumes exactly the history it ends
//! or nothing.
//!
//! The host's part is IO alone: [`HistoryRecording`] stores and returns
//! frames, [`HistoryQueue`] activates an execution, and [`HistoryLease`]
//! applies and reports one row's pointer. This module makes every decision
//! between them.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::time::Duration;

use uuid::Uuid;
use vala_verify_history::{
    Candidate, Chain, Facts, HeldFrame, History, HistoryError, HistoryKey, HistoryReader, Pointer,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::error::WyrdError;
use wyrd_spec::reference::CardRef;

use crate::state::StateError;
use crate::{VerificationQueue, VerificationRecording};

/// First wait before an uncertain append or selection is tried again.
const RETRY_INITIAL: Duration = Duration::from_millis(50);
/// Longest wait between those tries.
const RETRY_MAX: Duration = Duration::from_secs(5);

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
    /// One claim's access to its queue row.
    type Lease: HistoryLease;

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

/// Incremental progress over the recording `W`, advanced under its claim's
/// lease from the pointer the claim was taken with.
pub struct SelectedProgress<W: HistoryRecording> {
    /// Stores the frames.
    recording: W,
    /// What is stored beside each frame.
    owner: W::Owner,
    /// Selects under this claim's lease.
    lease: W::Lease,
    /// The execution the lease holds.
    key: HistoryKey,
    /// The pair the claim found selected.
    selected: Pointer,
}

impl<W: HistoryRecording> SelectedProgress<W> {
    /// The progress of the execution `key` that `lease` holds, which its
    /// claim found at `selected`, stored for `owner`.
    pub const fn new(
        recording: W,
        owner: W::Owner,
        lease: W::Lease,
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

    /// The execution this progress is of.
    pub(crate) const fn key(&self) -> HistoryKey {
        self.key
    }

    /// The ledger its buffers are charged to.
    pub(crate) fn ledger(&self) -> &ByteLedger {
        self.recording.ledger()
    }

    /// The history the claim's pointer selects, made of `frames`, read on
    /// every claim because revision zero holds the input. Its admission must
    /// name `cards`, the exact Verifier and subject the claim would run, so
    /// no other Card continues it; `None` when its target cannot run.
    ///
    /// # Errors
    /// Returns those of [`read_history`], and [`StateError::Mismatched`] for
    /// another Verifier or subject.
    pub async fn recover(
        &self,
        frames: W::Frames,
        cards: Option<(&CardRef, &CardRef)>,
    ) -> Result<History, StateError> {
        let history = read_history(frames, self.ledger(), self.key, self.selected).await?;
        let admitted = &history.admission.identity;
        if cards.is_some_and(|cards| cards != (&admitted.verifier, &admitted.subject)) {
            return Err(StateError::Mismatched);
        }
        Ok(history)
    }

    /// Wait for the host's capacity for one revision.
    pub(crate) fn reserve(&self) -> impl Future<Output = W::CheckpointReservation> + Send {
        self.recording.reserve_checkpoint()
    }

    /// Record `facts` as the revision after `chain`, select it once every
    /// frame is acknowledged, and return where it ends once this claim may
    /// continue from it; `None` stops the writer.
    pub(crate) async fn persist(
        &self,
        reservation: W::CheckpointReservation,
        chain: Chain,
        facts: Facts,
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

#[cfg(test)]
pub(crate) mod tests;
