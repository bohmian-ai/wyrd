//! One Verifier execution: the graph walk and the contracts its executors
//! and hosts implement.
//!
//! [`VerificationGraph`] runs direct and queued executions alike. It hands
//! a [`BlockCall`] to an [`ActionExecutor`] or a [`CheckExecutor`], records
//! progress through [`Checkpoints`], and accounts an invocation's tool
//! calls and unfinished host work with [`ToolCallsOwner`] and [`HostWork`].
//! [`EvidenceReader`] serves the execution's original evidence, against
//! which [`classify_citations`] judges every citation, and [`DriftChecks`]
//! maps scored drift reports to judgments. [`TraceSource`] supplies the
//! spans `trace` checks read. Assertions, comparison operators and JSONPath
//! extraction are pure functions over JSON.
//!
//! This crate performs no IO and names no model provider, provider media or
//! tool registry; hosts and the Agent executor bring those.

mod assertion;
mod block;
mod calls;
mod checkpoints;
mod citation;
mod drift;
mod error;
mod graph;
mod jsonpath;
mod operators;
mod trace;

pub use assertion::{Compared, capture_actual, evaluate_item_mode, evaluate_single};
pub use block::{
    ActionExecutor, ActionOutput, BlockCall, BoundJson, CallInput, CallValue, CheckExecutor,
    CheckOutput, EffectBound, Position, Retained,
};
pub use calls::{HostWork, Recorder, Settlement, ToolCalls, ToolCallsOwner};
pub use checkpoints::{Checkpoints, Growth, Unrecorded};
pub use citation::{
    EvidenceReader, EvidenceReferences, citation_reasons, classify_citations, resolve_references,
};
pub use drift::DriftChecks;
pub use error::{BlockError, EngineError, ExecError};
pub use graph::{BLOCK_DURATION_SECONDS, BlockClock, Decisions, VerificationGraph, conform};
pub use jsonpath::extract_jsonpath_from;
pub use operators::{OperatorVerdict, evaluate_condition, evaluate_operator};
pub use trace::{InMemoryTraceSource, TraceSource, TraceUnavailable};
