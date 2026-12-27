//! `wyrd-sql` integration target.
//!
//! Every integration test of this crate links into this one binary so the
//! crate's dependency cone is linked once. Each submodule owns one surface;
//! nextest selects a surface with `-E 'test(/^<module>::/)'`.

/// Test-environment database logins for cases that bypass `PgFixture`.
mod logins;
mod pg_admin_principals;
/// Verified-contact revision history.
mod pg_auth_contacts;
mod pg_cards_declare;
/// Code-review cache metadata: pointer publication, collection claims and context expiry.
mod pg_code_review_cache;
mod pg_drift_baselines;
mod pg_gateway_prices;
mod pg_gateway_usage;
/// Tenant GitHub installation slots, revision fences and login state.
mod pg_github_installations;
/// One notification listener subscribed to several channels.
mod pg_listener;
/// Required company SSO and its credential sweep.
mod pg_login_policy;
mod pg_login_state;
mod pg_migration;
mod pg_operator_connections;
mod pg_platform_identity;
mod pg_platform_social;
mod pg_query_compile;
/// Storage history proof: server watermarks, gaps, fenced publication and isolation.
mod pg_storage_coverage;
/// Cross-tenant stored-secret maintenance slots.
mod pg_stored_secrets;
/// Subscription operations: who settles one and what it grants.
mod pg_subscriptions;
/// Tenant resource policy lifecycle, refresh claims, member limit and pricing.
mod pg_tenant_policies;
mod pg_tenant_slug;
/// Scheduled and pull request work selecting its acknowledged input.
mod pg_verification_activation;
mod pg_verification_bindings;
/// Per-author finding feedback revisions, paging and tenant isolation.
mod pg_verification_feedback;
/// The prospective queue migration and the selected progress it installs.
mod pg_verification_progress;
mod pg_verifier_executions;
/// Workspace deletion: recovery, holds, removal and reapplied decisions.
mod pg_workspace_deletions;
