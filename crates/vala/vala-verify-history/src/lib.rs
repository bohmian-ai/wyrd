//! The stored form of one Verifier execution's recoverable state.
//!
//! A history is incremental: revision zero is the admitted input, each later
//! revision holds only the [`Fact`]s recorded since, and [`HistoryReader`]
//! folds exactly the revisions a selected [`Pointer`] reaches. Recovery and
//! inspection read through this crate. [`Lifecycle`] is the summary of a
//! history that is published for discovery. Hosts own the physical rows,
//! authorization and the selection of the pointer.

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
