//! Feature-scoped HTTP adapter components.

pub mod admin;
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
pub mod storage;
pub mod verification;
