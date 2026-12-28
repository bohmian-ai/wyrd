//! The stored forms of one Verifier execution's recoverable state.
//!
//! A host stores one of two. A checkpoint is whole and replaces the one
//! before it. A history is incremental: revision zero is the admitted input,
//! each later revision holds only the [`Fact`]s recorded since, and
//! [`HistoryReader`] folds exactly the revisions a selected [`Pointer`]
//! reaches. Recovery and inspection read either through this crate.
//! [`Lifecycle`] is the summary of either that is published for discovery.
//!
//! ## Checkpoints
//!
//! A checkpoint's value is the complete [`ExecutionState`] at one revision.
//! [`encode`] produces the value a host writes, and [`restore`] turns the
//! newest value a host read back into the state an execution resumes from
//! and an inspection reports, so both read one format. `wyrd-spec` owns the
//! format and its validation. Hosts own the physical row, authorization and
//! the lookup of the newest readable revision.

use serde_json::Value;
use wyrd_spec::verification::state::{ExecutionState, ExecutionStateError};

mod chain;
mod extent;
mod fact;
mod footprint;
mod lifecycle;
mod reader;

pub use chain::{
    Candidate, CandidateError, Chain, FRAME_BYTES, Frame, HISTORY_FORMAT, Header, HeldFrame,
    HistoryKey, Parent, Pointer,
};
pub use extent::Extent;
pub use fact::{
    Admission, Fact, Facts, GroupSelector, ScheduleSelector, SelectionRange, SlotSelection, Source,
    SourceRef, Submitted,
};
pub use footprint::Footprint;
pub use lifecycle::{
    Committed, Disposition, End, Judged, Lifecycle, LifecycleError, Terminal, Won, latest,
};
pub use reader::{EndReader, Ends, History, HistoryError, HistoryReader};

/// The complete value a checkpoint of `state` stores.
///
/// # Errors
/// Returns the JSON error when `state` does not serialize.
pub fn encode(state: &ExecutionState) -> Result<Value, serde_json::Error> {
    serde_json::to_value(state)
}

/// The revision and state held by `newest`, the newest readable checkpoint's
/// revision and value.
///
/// Pass `None` only when a successful read found no checkpoint: it restores
/// fresh state at revision 0. A failed read is the host's error to report,
/// never `None`, or an execution would restart over accepted progress.
///
/// # Errors
/// Returns [`ExecutionStateError::Incompatible`] for a value in a format this
/// release does not read, and [`ExecutionStateError::Malformed`] for one that
/// does not decode as its format.
pub fn restore(newest: Option<(i64, Value)>) -> Result<(i64, ExecutionState), ExecutionStateError> {
    match newest {
        Some((revision, value)) => Ok((revision, ExecutionState::decode(value)?)),
        None => Ok((0, ExecutionState::fresh())),
    }
}

#[cfg(test)]
mod tests {
    use super::{encode, restore};
    use serde_json::{Value, json};
    use wyrd_spec::verification::TaskId;
    use wyrd_spec::verification::execution::Producer;
    use wyrd_spec::verification::state::{
        EXECUTION_STATE_FORMAT, ExecutionState, ExecutionStateError, InvocationRecord,
    };

    /// A state holding one unsettled attempt that spent two tool calls, and
    /// its stored value written out by hand.
    ///
    /// # Panics
    /// Panics when the static step id is invalid, which it is not.
    fn stored() -> (ExecutionState, Value) {
        let step = TaskId::new("review").expect("a static step id is valid");
        let state = ExecutionState {
            sequence: 1,
            invocations: vec![InvocationRecord {
                sequence: 1,
                producer: Producer::plain(&step, 1),
                settlement: None,
                tool_calls_spent: 2,
                released: false,
            }],
            ..ExecutionState::fresh()
        };
        let value = json!({
            "format": EXECUTION_STATE_FORMAT,
            "sequence": 1,
            "invocations": [{
                "sequence": 1,
                "producer": {
                    "step_id": "review",
                    "item_index": null,
                    "iteration_index": null,
                    "attempt": 1,
                },
                "tool_calls_spent": 2,
            }],
            "publications": [],
        });
        (state, value)
    }

    /// Each direction agrees with the hand-written stored value on its own,
    /// so changing both together cannot hide a format break, and the stored
    /// revision is kept.
    ///
    /// # Panics
    /// Panics when the written value or the restored state differs.
    #[test]
    fn a_checkpoint_keeps_its_stored_format_and_revision() {
        let (state, value) = stored();
        assert_eq!(encode(&state).expect("the state encodes"), value);
        assert_eq!(restore(Some((7, value))), Ok((7, state)));
    }

    /// Only the absence of a checkpoint restores fresh state at revision 0:
    /// a value in another format is incompatible and one that does not
    /// decode is malformed.
    ///
    /// # Panics
    /// Panics when absence is refused, or an unreadable value restores or is
    /// refused as the other error.
    #[test]
    fn only_an_absent_checkpoint_restores_fresh() {
        assert_eq!(restore(None), Ok((0, ExecutionState::fresh())));
        let newer = EXECUTION_STATE_FORMAT + 1;
        assert_eq!(
            restore(Some((3, json!({ "format": newer })))),
            Err(ExecutionStateError::Incompatible {
                found: u64::from(newer)
            })
        );
        assert!(matches!(
            restore(Some((3, json!({ "format": EXECUTION_STATE_FORMAT })))),
            Err(ExecutionStateError::Malformed(_))
        ));
    }
}
