//! Verification control plane: binding status, manual runs, and run status.
//!
//! [`service::VerificationControl`] owns the operations; HTTP and MCP are thin
//! projections of it.

pub mod deliveries;
pub mod reviews;
pub mod routes;
pub mod search;
pub mod service;
pub mod sql;

pub use routes::verification_router;
