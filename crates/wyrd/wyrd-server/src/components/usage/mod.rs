//! Tenant ingress and storage usage accounting: the read of
//! `bifrost.system.usage_hourly` and `bifrost.system.storage_hourly`, and
//! direct Scribe usage emission.
//!
//! [`service::UsageReports`] owns the authorized tenant read every surface
//! projects; HTTP and MCP are thin adapters of it.
//! [`projector::ScribeUsageEmitter`] writes published Scribe usage summaries
//! directly to `bifrost.system.usage_hourly` through the process Scribe outbox.

pub mod projector;
pub mod routes;
pub mod service;

pub use routes::usage_router;
