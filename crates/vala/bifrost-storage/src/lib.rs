//! Bifrost storage tier.
//!
//! Owns everything Bifrost keeps durably or retains across queries, below the
//! Scribe, Forge, and Oracle roles: object storage and its byte, footer, and
//! dictionary caches; the Iceberg catalog and table layouts; the Vortex
//! representation, sealing, and publication types; the shared resource
//! governor, memory depot, and spill budget; and the cluster membership
//! contracts the roles share.
//!
//! Retained caches own immutable backing only. A published dictionary,
//! fingerprint table, or opened file is charged to the node's metadata
//! reservation while the cache holds it; execution borrows it through an
//! `Arc`, so eviction never invalidates a live borrower and the charge settles
//! to zero when the last owner drops. Preparation, session lookup, physical
//! slicing, and binding belong to execution, which depends on this crate and
//! never the reverse.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

pub mod catalog;
pub mod cluster;
pub mod contracts;
pub mod limits;
pub mod maintenance;
pub mod namespaces;
pub mod otlp_contract;
pub mod parquet;
pub mod profile;
pub mod profile_v2;
pub mod resources;
pub mod scan_sizing;
pub mod schema;
pub mod storage;
pub mod stream_identity;
pub mod tables;
pub mod usage;
pub mod vortex;

pub use vortex::variant::history::{
    HistoryBinding, HistoryBuilder, HistoryClass, HistoryColumn, HistoryEncoding, HistoryError,
    HistoryPart, HistoryRows, HistoryScope, HistorySegment,
};
