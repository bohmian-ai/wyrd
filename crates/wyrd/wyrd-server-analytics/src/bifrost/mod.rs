//! Bifrost OLAP catalog HTTP surface: RBAC-gated register/list/describe routes
//! over the shared `AnalyticsState.bifrost` handle, plus the `DataTypeSpec ↔ arrow`
//! conversion and schema fingerprinting the register path needs.

pub mod expiration;
pub mod routes;
pub mod service;
