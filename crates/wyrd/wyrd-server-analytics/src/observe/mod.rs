//! Typed Observe, Trace detail, and Home Services projections.

/// HTTP routes for Observe, Trace detail, and Home Services.
pub mod routes;
/// Authorized Bifrost execution and typed result projection.
pub mod service;
/// Canonical parameterized SQL builders, domain schemas, and opaque cursors.
pub mod sql;

pub use routes::observe_router;
