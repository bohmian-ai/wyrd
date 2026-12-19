//! Single-flight, cancellation-aware byte-sortedness proof cell shared by
//! the Top-K dictionary resolvers through the process-wide sortedness cache.

use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::storage::SingleFlightGate;

/// Lifecycle of a [`SortednessProof`] cell.
#[derive(Default)]
enum ProofState {
    /// No verdict: never proven, or the last proof failed.
    #[default]
    Unproven,
    /// A leader is proving outside the lock; followers wait on its gate.
    Proving(Arc<SingleFlightGate>),
    /// The published verdict.
    Proven(bool),
}

/// Fallible single-flight byte-sortedness proof shared through
/// [`ImmutableDictSortednessCache`]. The cell's lock is held only to read
/// the state or elect a leader; the leader proves outside it while concurrent
/// callers wait on its gate, cancellation-aware. Only a successful proof is
/// published: a failed, cancelled, or panicking one leaves the cell unproven,
/// so every waiter and later caller retries instead of reading a verdict
/// nobody proved.
#[derive(Default)]
pub(super) struct SortednessProof(Mutex<ProofState>);

/// Election held by the leader of a [`SortednessProof`]; dropping it
/// publishes [`Self::verdict`] (or leaves the cell unproven when `None`) and
/// wakes every follower.
struct ProofLeader<'a> {
    /// Cell being proven.
    proof: &'a SortednessProof,
    /// Gate the followers wait on.
    gate: Arc<SingleFlightGate>,
    /// Verdict to publish, set only once the proof succeeds.
    verdict: Option<bool>,
}

impl Drop for ProofLeader<'_> {
    fn drop(&mut self) {
        *self.proof.lock() = self.verdict.map_or(ProofState::Unproven, ProofState::Proven);
        self.gate.complete();
    }
}

impl SortednessProof {
    /// Locks the cell's state; poisoning is ignored because every state is
    /// valid.
    fn lock(&self) -> std::sync::MutexGuard<'_, ProofState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the published verdict, else elects one caller to run `prove`
    /// outside the lock and publish its verdict if it succeeds; other callers
    /// wait for that leader, polling `cancel`, and retry if it published
    /// nothing. Returns `Ok(None)` when `cancel` fires while waiting.
    ///
    /// # Errors
    ///
    /// Returns the leader's error of `prove`, leaving the cell unproven.
    pub(super) fn prove_within<E>(
        &self,
        cancel: Option<&CancellationToken>,
        prove: impl FnOnce() -> Result<bool, E>,
    ) -> Result<Option<bool>, E> {
        let gate = loop {
            let leader = {
                let mut state = self.lock();
                match &*state {
                    ProofState::Proven(sorted) => return Ok(Some(*sorted)),
                    ProofState::Proving(gate) => Err(Arc::clone(gate)),
                    ProofState::Unproven => {
                        let gate = Arc::new(SingleFlightGate::new());
                        *state = ProofState::Proving(Arc::clone(&gate));
                        Ok(gate)
                    }
                }
            };
            match leader {
                Ok(gate) => break gate,
                Err(gate) if gate.wait(cancel).is_err() => return Ok(None),
                Err(_) => {}
            }
        };
        let mut leader = ProofLeader { proof: self, gate, verdict: None };
        let sorted = prove()?;
        leader.verdict = Some(sorted);
        Ok(Some(sorted))
    }

    /// [`Self::prove_within`] for a caller that waits uncancellably.
    ///
    /// # Errors
    ///
    /// Returns the leader's error of `prove`, leaving the cell unproven.
    ///
    /// # Panics
    ///
    /// Never: an uncancellable wait always settles.
    #[cfg(test)]
    pub(super) fn get_or_try_prove<E>(&self, prove: impl FnOnce() -> Result<bool, E>) -> Result<bool, E> {
        Ok(self.prove_within(None, prove)?.expect("uncancellable wait settles"))
    }

    /// Whether no caller is proving this cell now, so its slot may be
    /// reclaimed: it holds a published verdict or an unproven (possibly
    /// failed) proof.
    pub(super) fn is_idle(&self) -> bool {
        match self.0.try_lock() {
            Ok(state) => !matches!(*state, ProofState::Proving(_)),
            Err(std::sync::TryLockError::Poisoned(state)) => {
                !matches!(*state.into_inner(), ProofState::Proving(_))
            }
            Err(std::sync::TryLockError::WouldBlock) => false,
        }
    }
}
