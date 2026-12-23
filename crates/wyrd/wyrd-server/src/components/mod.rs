//! Feature-scoped HTTP adapter components.

pub mod admin;
/// Saved queries, charts and dashboards.
pub mod analytics;
pub mod auth;
pub mod cards;
/// Experiment tracking Runs, records, and comparisons.
pub mod experiments;
pub mod gateway;
/// Tenant GitHub App connection, webhooks and installation tokens.
pub mod github;
pub mod health;
pub mod operators;
pub mod platform;
pub mod principals;
/// Isolated operator Verifier publication and public result projection.
pub mod protected;
pub mod rum;
pub mod storage;
/// Tenant resource policy administration, the budget cache and its refresh.
pub mod tenant_policy;
/// Tenant ingress accounting reads and the background usage projector.
pub mod usage;
pub mod verification;
