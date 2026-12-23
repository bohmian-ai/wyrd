//! Saved analytics: tenant-owned queries, charts and dashboards with
//! immutable revisions, explicit sharing, and execution as the viewer.

pub mod routes;
mod service;

pub use service::Analytics;

pub use routes::analytics_router;
