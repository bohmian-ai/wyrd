//! Tenant browser real-user monitoring.
//!
//! Applications, relayed batch ingestion into `bifrost.rum.events`, private
//! source maps, and typed session, error, and performance reads.

mod routes;
mod service;
mod source_map;
mod sql;

pub use routes::rum_router;
pub use service::Rum;
