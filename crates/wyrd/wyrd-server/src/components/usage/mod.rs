//! Tenant ingress accounting: the read of `bifrost.system.usage_hourly` and
//! the background projector that records it.
//!
//! [`service::UsageReports`] owns the authorized tenant read every surface
//! projects; HTTP and MCP are thin adapters of it. [`projector::UsageProjector`] drains the
//! durable usage custody `vala_sql::queries::usage::UsageCustody` holds into
//! the usage table through the process Scribe outbox.

pub mod projector;
pub mod routes;
pub(crate) mod service;

pub use routes::usage_router;
