//! SQL query modules for Wyrd-owned schemas.
//!
//! Tenant-scoped modules take [`crate::TenantConn`] so every query runs inside
//! the transaction that has `app.current_tenant` bound. Platform modules take a
//! platform executor explicitly: the tenant pool reaches the tenant directory
//! only through SECURITY DEFINER functions, while platform operations use the
//! platform operator pool. Query modules do not open nested transactions,
//! use savepoints, or coordinate transactions with Vala query modules; Vala
//! observes committed Wyrd state directly or through the future outbox path.

/// Saved analytics queries, charts, dashboards and their revisions.
pub mod analytics;
pub mod auth;
pub mod cards;
/// Code-review pipeline cache metadata: snapshot pointers, snapshot records and contexts.
pub mod code_review_cache;
pub mod destinations;
pub mod drift_baselines;
/// Experiment tracking Run registration in `wyrd.experiment_runs`.
pub mod experiment_runs;
pub mod gateway;
pub mod gateway_admission;
/// Tenant GitHub App installation associations in `wyrd.github_installations`.
pub mod github_installations;
pub mod operator_connections;
pub mod operator_dispatches;
pub mod platform;
/// Browser RUM applications, event receipts, and the source-artifact index.
pub mod rum;
/// Tenant-scoped investigation short links in `wyrd.short_links`.
pub mod short_links;
pub mod storage;
/// Subscription changes reserved for and settled from a billing authority.
pub mod subscriptions;
/// Tenant resource policy revisions, refresh scheduling and pricing revisions.
pub mod tenant_policies;
pub mod verification;
/// Current per-author assessments of code review findings in `wyrd.verification_finding_feedback`.
pub mod verification_feedback;
/// Completed executions, settled with what their producers keep.
pub mod verification_settlement;
pub mod verification_target;
pub mod verifier_executions;
pub mod workspace_deletions;
