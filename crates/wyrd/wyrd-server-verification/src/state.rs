//! The live state of one hosted claim.

use vala_verify::RunState;

use crate::control::service::ScribeRecording;

/// One claim's live state, recorded through the process Scribe outbox.
pub type HostedRunState = RunState<ScribeRecording>;
