//! Process Scribe outbox, diagnostic writer,
//! direct Scribe usage emitter, and explicit-field audit event builders.
//!
//! Server-tier dependency: [`wyrd_server_foundation`] only. Producers own
//! admission, policy, and execution semantics and decide what to stage here.

pub mod audit;
pub mod capture;
pub mod diagnostics;
#[cfg(any(test, feature = "test-support"))]
pub mod recording;
pub mod scribe_outbox;
pub mod usage;

pub use audit::{audit_event_from_fields, audit_event_unauthenticated};
pub use capture::{CallCapture, CaptureDrop, GatewayCallContext, PayloadObjects, object_path};
pub use diagnostics::{DIAGNOSTIC_PERMITS, DiagnosticWriter};
#[cfg(any(test, feature = "test-support"))]
pub use scribe_outbox::{EncodingHold, keyed_lane, payload_ipc};
pub use scribe_outbox::{
    FRAMES_IN_FLIGHT, FramePayload, InputActivity, Owner, PEER_SUBMIT_TIMEOUT,
    PULL_REQUEST_HISTORY_LANE, SCRIBE_BYTES, SCRIBE_CAPACITY, SCRIBE_DELIVERIES, SCRIBE_LANES,
    SCRIBE_WRITERS, ScribeBatch, ScribeOutbox, ScribePeers, ScribeRefusal, ScribeRoute, ScribeSink,
    ScribeTable, ScribeWrite, ServerSpanSink, TENANT_SPAN_PERMITS, fenced_batch_id, project_spans,
};
pub use usage::ScribeUsageEmitter;
