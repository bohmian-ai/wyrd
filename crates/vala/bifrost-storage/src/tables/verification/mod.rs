//! Verifier-shared Bifrost tables.
//!
//! Each verification fact is stored once:
//! `bifrost.verification.execution_history` holds each execution's private
//! frames: its input, its progress and its result.
//! `bifrost.verification.executions` holds its published lifecycle, one row
//! per version. `bifrost.verification.evidence` holds published deferred
//! evidence before and while the executions that consume it run, and
//! `bifrost.verification.approvals` the human decisions their approval
//! steps wait on. `bifrost.verification.deliveries` holds each settled attempt
//! to send a failed execution's reactions.

mod approvals;
mod deliveries;
mod evidence;
mod execution_history;
mod executions;

pub use approvals::{ApprovalsTable, REASON};
pub use deliveries::DeliveriesTable;
pub use evidence::{EVIDENCE, EvidenceTable};
pub use execution_history::{DATA, ExecutionHistoryTable};
pub use executions::ExecutionsTable;
