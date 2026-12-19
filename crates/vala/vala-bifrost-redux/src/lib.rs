//! Bifrost Redux — isolated rebuild of the Bifrost ingest and query engine.
//!
//! This crate implements the multi-pod Scribe (WAL + memtable + Parquet seal),
//! Oracle (fused scan + read audit), and Gate (auth + dispatch) roles without
//! depending on `vala-bifrost`. Forge (single-writer Iceberg committer +
//! compaction) lives in `bifrost-forge` and is re-exported here.
//!
//! Per CONTRACTS §13, this crate MUST NOT depend on `vala-bifrost` in any form.
//! Shared logic is copied, not imported.

#[cfg(feature = "bench-support")]
pub mod bench_support;
pub mod bulk;

pub use bifrost_forge::forge;
pub use bulk::{BulkIngest, BulkIngestConfig, BulkIngestError, BulkLoadRequest};
pub mod gate;
#[warn(clippy::cognitive_complexity, clippy::too_many_lines)]
pub mod oracle;
pub use crate::oracle::vortex_engine::{dict_eval, german_str, morsel};
pub use bifrost_ingest::scribe;
use bifrost_storage::otlp_contract;
pub(crate) use bifrost_storage::profile;
pub use bifrost_storage::{
    catalog, cluster, contracts, limits, maintenance, namespaces, parquet, resources, scan_sizing,
    schema, storage, stream_identity, tables, vortex,
};

/// Exact-partition fixtures shared by unit, integration, and harness tests;
/// owned by `bifrost-ingest`.
#[cfg(any(test, feature = "test-support"))]
pub use bifrost_ingest::partition_fixtures;

#[cfg(test)]
pub(crate) use bifrost_ingest::test_support;
