//! Bifrost physical execution tier.
//!
//! Owns the operators that turn a planned Bifrost query into record batches:
//! the Vortex scan and its per-file preparation, the fused aggregate, distinct,
//! Top-K, unordered-limit, and two-pass operators, the grouped engine, and the
//! hash partitioning the distributed exchange shares. It depends only on the
//! storage tier and never on Oracle, Scribe, or Forge.
//!
//! Oracle owns everything around execution: admission, the execution grant,
//! the audited read decision, live dispatch, degraded-source accounting,
//! remote orchestration, and the per-query profile. It resolves the concrete
//! inputs of each admitted attempt once and publishes them to execution
//! through [`attempt::ExecutionAttempt`]; the memory pool arrives through the
//! `TaskContext`. A planned or cached plan therefore never holds an attempt's
//! cancellation, pool, grant, diagnostic accumulator, or live dispatch.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

pub mod aggregate_exec;
pub mod attempt;
pub mod diagnostics;
pub mod engine;
pub mod errors;
pub mod fused;
pub(crate) mod hash_partition;
pub mod hot_files;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixtures;
pub mod vortex_scan;

use bifrost_storage::{catalog, resources, storage, tables, vortex};
