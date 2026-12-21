//! Bifrost Forge — the single-writer maintainer of published Bifrost tables.
//!
//! [`forge`] owns leadership, publication of staged Scribe output into Iceberg,
//! managed compaction, live reconciliation, snapshot expiry, and orphan cleanup.
//! Forge consumes the lossy staging-file wake-ups Scribe raises through
//! `bifrost_storage::maintenance`, so publication is scheduled without polling.
//!
//! Forge builds on `bifrost-storage` alone: it never depends on Scribe ingest,
//! Oracle query, or physical execution, so producers, consumers, and the
//! maintainer stay independently compilable.
#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

pub mod forge;
