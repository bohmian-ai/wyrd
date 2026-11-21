//! Experiment tracking: Runs of an Experiment, what they record, and the
//! reads that compare them.
//!
//! [`service::Tracking`] owns the behavior, [`routes`] adapts it to HTTP, and
//! [`history`] projects records into and out of the `bifrost.experiments`
//! tables.

mod history;
pub mod routes;
pub mod service;

pub use routes::experiments_router;
