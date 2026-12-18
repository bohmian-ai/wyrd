//! File-local exact identifier indexes, detached range reopening, and span
//! trace/link/conversation selection.
//!
//! Callers bind one field once with [`IdentityBinding`] (preserving distinct
//! extraction for scalar columns vs repeated list-of-struct targets), encode an
//! ordered Arrow batch into separately addressable immutable ranges with
//! [`EncodedIdentity::encode`], and reopen those ranges without builder or
//! batch state via [`ReopenedIdentity::open`].
//!
//! Optional split-block Bloom filters reuse [`crate::vortex::bloom`] for
//! possible-file pruning, while every match verifies full binary or UTF-8 key
//! equality against the sorted key directory and directory-bound coordinate
//! integrity checksums. Uncovered files evaluate identically via
//! [`exact_lookup`] and [`exact_lookup_many`]. Relationship expansion (1-hop
//! inbound links and conversation grouping) lives outside key comparison in
//! [`traces`].
//!
//! Every proportional allocation grows through [`Charged`] backed by the
//! shared [`crate::vortex::text::TextWork`] reservation owner under caller
//! grants and interruption checks.

#[cfg(test)]
mod acceptance;
mod binding;
mod error;
mod format;
mod index;
#[cfg(test)]
mod regressions;
pub mod traces;
mod work;

pub use binding::{ExtractionMode, IdentityBinding, KeyShape, ResolvedKeyColumn, VisibilityMask};
pub use error::IdentityError;
pub use format::{
    DetachedIdentityRanges, EncodedIdentity, IdentityBuildOptions, OwnedIdentityRanges,
};
pub use index::{ReopenedIdentity, exact_lookup, exact_lookup_many};
pub use traces::{
    ChargedSpanBodies, ChargedSpanMetadata, FileRowSelection, SpanMetadataRow, TraceFileSlice,
    decode_span_bodies, exact_direct_linked_trace_walk, resolve_conversation_across_files,
    resolve_direct_linked_traces, select_span_metadata, sort_span_batch_service_time,
    span_conversation_id_binding, span_incoming_link_binding, span_trace_id_binding,
};
pub use work::{Charged, IdentityObservations, IdentityWork, WorkUnit};
