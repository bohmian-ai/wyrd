//! Verifier-shared Bifrost tables.
//!
//! Each verification fact is stored once:
//! `bifrost.verification.execution_inputs` holds each execution's one input
//! record, `bifrost.verification.execution_outputs` each result's detailed
//! judgment, and `bifrost.verification.results` each result's payload-free
//! summary. `bifrost.verification.execution_events` holds the progress
//! history of queued executions while and after they run.
//! `bifrost.verification.evidence` holds published deferred evidence before
//! and while the executions that consume it run, and
//! `bifrost.verification.approvals` the human decisions their approval
//! steps wait on. `bifrost.verification.deliveries` holds each settled attempt
//! to send a failed execution's reactions.
//!
//! `bifrost.verification.execution_history` holds each execution's private
//! frames and `bifrost.verification.executions` its published lifecycle.

mod approvals;
mod deliveries;
mod evidence;
mod execution_events;
mod execution_history;
mod execution_inputs;
mod execution_outputs;
mod executions;
mod results;

pub use approvals::{ApprovalsTable, REASON};
pub use deliveries::DeliveriesTable;
pub use evidence::{EVIDENCE, EvidenceTable};
pub use execution_events::{ExecutionEventsTable, VALUE};
pub use execution_history::{DATA, ExecutionHistoryTable};
pub use execution_inputs::{ACTIVATION, ExecutionInputsTable, INPUTS};
pub use execution_outputs::{ExecutionOutputsTable, OUTPUT};
pub use executions::ExecutionsTable;
pub use results::ResultsTable;
