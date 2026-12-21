//! Bifrost Oracle — the query serving tier and the server-facing Bifrost facade.
//!
//! Owns Oracle (admission, planning, the audited read decision, live and remote
//! dispatch, and the per-query profile), Gate (ingest authentication and
//! dispatch), and bulk ingest. Physical execution lives in `bifrost-execution`,
//! Scribe in `bifrost-ingest`, Forge in `bifrost-forge`, and the shared catalog,
//! storage, and table contracts in `bifrost-storage`; the modules re-exported
//! below give the server one Bifrost import root.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

#[cfg(feature = "bench-support")]
pub mod bench_support;
pub mod bulk;

pub use bifrost_forge::forge;
pub use bulk::{BulkIngest, BulkIngestConfig, BulkIngestError, BulkLoadRequest};
pub mod gate;
pub mod oracle;
pub use crate::oracle::vortex_engine::{dict_eval, german_str, morsel};
pub use bifrost_ingest::scribe;
use bifrost_storage::otlp_contract;
pub(crate) use bifrost_storage::profile;
pub use bifrost_storage::{
    catalog, cluster, contracts, limits, maintenance, namespaces, parquet, resources, scan_sizing,
    schema, storage, stream_identity, tables, usage, vortex,
};

/// Exact-partition fixtures shared by unit, integration, and harness tests;
/// owned by `bifrost-ingest`.
#[cfg(any(test, feature = "test-support"))]
pub use bifrost_ingest::partition_fixtures;

#[cfg(test)]
pub(crate) use bifrost_ingest::test_support;
