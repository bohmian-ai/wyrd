//! The Verifier engine.
//!
//! [`VerificationEngine`] is the one process handle: it admits, executes and
//! records each direct request over the host's [`ExecutionResources`] and
//! [`VerificationRecording`], and submits queued work to the host's
//! [`VerificationQueue`] once its input is durable, whose claims its
//! [worker](VerificationEngine::run_worker) runs. [`RunState`] owns the live,
//! recoverable state of one claimed queued execution, and [`Claim`] drives that
//! claim to its one fenced settlement. The graph both run is
//! [`vala_verify_eval::VerificationGraph`], whose blocks one [`Dispatcher`]
//! per execution routes to the host's [`ExecutionScope`]. Agent blocks run
//! on Skald through [`vala_verify_agent`].
//!
//! ## Engine boundary
//!
//! - The engine never binds dynamic-language runtimes. There is no
//!   language-binding feature on this crate.
//! - The engine never touches IO directly. Hosts inject the operations
//!   of an [`ExecutionScope`].
//!
//! ## Public surface
//!
//! - [`VerificationEngine`] - the process engine, its queued worker and its
//!   host contracts.
//! - [`RunState`] - one claim's live state and its background persistence.
//! - [`Claim`] - one claim's operation over its [`ClaimHost`], ending in one
//!   [`ClaimSettlement`], and the one classification of its failures.
//! - [`ClaimRecording`] - how a claim persists and recovers its state: whole
//!   checkpoints, or [`SelectedProgress`], the incremental history the queue
//!   selects one revision of at a time.
//! - [`HistoryAccount`] - what such a history holds and has promised, within
//!   its limits.
//! - [`Dispatcher`] - one execution's block routing over the host's
//!   operations, and [`Publisher`], its tools' publication routing.

mod account;
mod claim;
mod dispatch;
mod engine;
mod progress;
mod state;

pub use account::{HistoryAccount, Need, Reserved};
pub use claim::{
    CAPABILITY_UNAVAILABLE, Claim, ClaimFacts, ClaimHost, ClaimTarget, EVIDENCE_UNAVAILABLE,
    EXECUTION_EXHAUSTED, EXECUTION_INTERRUPTED, EXECUTION_TIMED_OUT, EngineOutcome, INPUT_INVALID,
    RESULT_INVALID, RUNTIME_BUSY, ReadFailure, Requeue, STATE_INCOMPATIBLE, STATE_UNAVAILABLE,
    SYSTEM_PRINCIPAL_MISSING, VERIFIER_INVALID,
};
pub use dispatch::{
    Dispatcher, ExecutionScope, PublicationHost, PublicationSource, PublishCall, Publisher,
    cancellable,
};
pub use engine::{
    ClaimSettlement, DirectError, DirectRecord, DirectTarget, ExecutionResources, Settled,
    SubmissionReservation, VerificationEngine, VerificationQueue, VerificationRecording,
};
pub use progress::{
    Append, Captured, ClaimRecording, HistoryFrames, HistoryLease, HistoryQueue, HistoryRecording,
    Observed, Recovered, SelectedProgress, Selection, read_history,
};
pub use state::{
    CheckpointRecord, Decision, PublicationAcceptance, PublicationBudget, PublicationCall,
    PublicationLimit, RunState, StateError, StateRow, approval_id,
};
