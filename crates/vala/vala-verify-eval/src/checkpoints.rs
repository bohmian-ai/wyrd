//! The invocation record a queued execution keeps while its graph runs.

use wyrd_spec::verification::execution::{InputWait, InvocationSettlement, Producer};
use wyrd_spec::verification::state::{ApprovalOccurrence, ControlRecord};

use crate::block::Retained;

/// The durable record of one queued execution's block invocations.
///
/// The engine records each action or check attempt before dispatching it and
/// commits the block's settlement before its dependents run, so a reclaimed
/// execution restores what settled and counts what never did. The host fences
/// both writes with the execution's lease; direct verify runs without one.
///
/// Every call updates the host's memory and returns: none waits for storage.
/// The host persists the recorded state in the background and waits for it
/// only where it flushes explicitly, outside this contract.
pub trait Checkpoints: Send + Sync {
    /// Record that the invocation attempt `producer` starts: a block, its
    /// item and iteration, and its one-based attempt.
    ///
    /// # Errors
    /// Returns a bounded reason when the record cannot commit, such as a lost
    /// lease; the attempt is then not dispatched.
    fn begin(&self, producer: &Producer) -> Result<(), String>;

    /// Forget the unsettled attempt `producer`, which was refused process
    /// capacity or its definition after its host work settled, so it spends
    /// no retry, while recording `tool_calls_spent`, the requests its
    /// invocation had spent, so the deferred retry resumes from that count.
    /// A host keeps the record of an attempt that already retained work as a
    /// spent attempt.
    ///
    /// # Errors
    /// Returns a bounded reason when the record cannot commit.
    fn forget(&self, producer: &Producer, tool_calls_spent: u32) -> Result<(), String>;

    /// Record that the unsettled attempt `producer`'s invocation has spent
    /// `tool_calls_spent` tool requests, called as each request spends one.
    ///
    /// Nothing waits for it to persist: a reclaimed invocation resumes from
    /// the latest count the host persisted, so a request spent just before
    /// an interruption may be spent again. A host that can no longer record
    /// ignores it; its next commit reports the failure.
    fn spent(&self, producer: &Producer, tool_calls_spent: u32);

    /// Commit `settled` as the outcome of the attempt `producer`.
    ///
    /// # Errors
    /// Returns a bounded reason when the settlement cannot commit; the block's
    /// dependents then do not run.
    fn settle(
        &self,
        producer: &Producer,
        settled: Retained<InvocationSettlement>,
    ) -> Result<(), String>;

    /// Record a scheduling decision recovery must reproduce rather than make
    /// again, such as a step's frozen fanout items or a speculative step's
    /// disposition, before anything depends on it.
    ///
    /// # Errors
    /// Returns a bounded reason when the decision cannot commit; nothing that
    /// depends on it then runs.
    fn control(&self, control: &ControlRecord) -> Result<(), String>;

    /// Record that the engine reached the undecided approval `occurrence`
    /// while other work may still run, so the host can offer it for a
    /// decision at once rather than only when the execution parks.
    /// Recording the same occurrence again changes nothing.
    ///
    /// # Errors
    /// Returns a bounded reason when the occurrence cannot be recorded, such
    /// as a lost lease; nothing downstream of it then runs.
    fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String>;

    /// Record `waits`, every declared task the engine holds before dispatch
    /// for deferred inputs not yet supplied, in task order, as the complete
    /// current snapshot while independent work may still run. Recording the
    /// same snapshot again changes nothing. Nothing waits for it to persist.
    ///
    /// # Errors
    /// Returns a bounded reason when the snapshot cannot be recorded, such
    /// as a lost lease; the drive then stops as for any checkpoint failure.
    fn waits(&self, waits: &[InputWait]) -> Result<(), String>;
}
