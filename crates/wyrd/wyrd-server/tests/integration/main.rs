//! `wyrd-server` integration target.
//!
//! Every integration test of this crate links into this one binary so the
//! crate's dependency cone is linked once. Each submodule owns one surface;
//! nextest selects a surface with `-E 'test(/^<module>::/)'`.

mod identity_e2e;
mod identity_ui_e2e;
/// Human approval steps decided over HTTP under one execution.
mod pg_approvals;
/// Rust-owned opaque browser sessions through `/auth/browser`.
mod pg_browser_sessions;
mod pg_card_declaration_route;
/// The server Citation Index across evidence views, citation validation,
/// storage, and restarts.
mod pg_citation_index;
/// The code-review pipeline over Wyrd object storage and Postgres cache custody.
mod pg_code_review_cache;
mod pg_deferred_evidence;
/// `dev:full`'s pull request review bootstrap over the development MockServer.
/// The durable publication backend of queued Verifier work.
#[cfg(feature = "test-support")]
mod pg_durable_verifier_work;
// Arms one-shot query faults, which exist only under `test-support`.
/// Experiment tracking reads and recording over real Postgres and Bifrost.
#[cfg(feature = "test-support")]
mod pg_experiment_tracking;
/// Experiment workspace end-to-end UI journey over real Postgres, Bifrost, and storage.
mod pg_experiment_ui_e2e;
// Inspects recovered WAL state through `replay_wal_directory`, which exists only
// under `vala-bifrost-redux/test-support`; this crate's `test-support` feature
// forwards it.
/// Saved queries, charts and dashboards over the authenticated HTTP routes.
mod pg_analytics;
/// The GitHub installation token facility against the GitHub App mock.
mod pg_github_connection;
/// GitHub Check and review delivery of pull request executions.
mod pg_github_delivery;
mod pg_github_pull_request_extraction;
mod pg_github_pull_requests;
#[cfg(feature = "test-support")]
mod pg_grpc_ingest_smoke;
mod pg_grpc_smoke;
/// Registered Artifact evidence and code through the hosted runtime.
mod pg_hosted_artifacts;
/// Hosted Agent context compaction, recovery, and authority journeys.
mod pg_hosted_compaction;
/// Uploaded verification Files through the hosted evidence reader.
mod pg_hosted_files;
mod pg_merge_http_protected;
mod pg_openapi_contract;
mod pg_operator_connection_routes;
#[cfg(feature = "test-support")]
mod pg_operator_delivery;
/// Principal discovery and Role assignment over the authenticated HTTP routes.
mod pg_principal_roles;
/// Disclosure checks across isolated deployment surfaces.
mod pg_protected_disclosure;
/// Isolated operator definitions and public projections.
mod pg_protected_requirements;
/// Protected evidence and feedback across tenants on one server.
mod pg_protected_tenants;
/// Registered requirements, resolution and invocation history across tenants.
mod pg_requirement_identity;
mod pg_requirements;
mod pg_router_smoke;
/// Browser RUM admission against tenant resource budgets.
mod pg_rum_admission;
mod pg_verification_routes;
// Arms one-shot query faults, which exist only under `test-support`.
#[cfg(feature = "test-support")]
mod pg_verification_groups;
#[cfg(feature = "test-support")]
mod pg_verification_runtime;
#[cfg(feature = "test-support")]
mod platform_admin_e2e;
/// The Python sandbox against the real hardened worker.
mod sandbox_worker;
#[cfg(feature = "storage-emulator")]
mod storage_e2e;
