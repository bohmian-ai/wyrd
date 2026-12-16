//! `wyrd-sdk-rust` integration target.
//!
//! Every integration test of this crate links into this one binary so the
//! crate's dependency cone is linked once. Each submodule is one story from
//! `fixtures/README.md`; nextest selects a story with
//! `-E 'test(/^<module>::/)'`.

/// One Service action read back as one connected trace timeline.
mod action_timeline;
/// Cards authored in code: two components, each verified by its own Verifier.
mod authoring;
mod declare_and_pull;
/// CI publishes a deferred input; the waiting pull request execution resumes.
mod deferred_evidence;
/// Queued work, acknowledged only once durably admitted.
mod durable_verifier_work;
/// Experiment trials recorded and read back through the tracking handle.
mod experiment_tracking;
mod gateway_admin;
/// Google Gemini Decisions through the Gateway, as checks and natively.
mod gateway_decisions;
mod gateway_inference;
/// TypeSafe Jev through the Gateway, natively and through Chat Completions.
mod gateway_jev;
/// The tenant GitHub App connection, through the SDK and a browser.
mod github_connection;
/// Agents write private scratch and publish it for the steps that read it.
mod hosted_agent_tools;
/// The admin-key local workflow, start to finish, without a publication flush.
mod local_development;
mod observe_a_run;
mod operator_connections;
mod otel_export;
/// Principal discovery and Role assignment through `Principals`.
mod principal_roles;
mod query_bifrost;
/// Common analytical SQL over part-published, part-live tables.
mod query_coverage;
/// A connected repository's review policy, declared and selected.
mod repository_declaration;
/// Browser RUM ingest, reads, and private source-map resolution.
mod rum;
/// Saved queries, charts and dashboards shared and run as each viewer.
mod saved_analytics;
mod saved_user_auth;
mod scheduled_drift_alerts_operator;
/// Every handle's `connect` forms against a real server.
mod sdk_client_instantiation;
/// The same workflow from a saved login, past access-token expiry.
mod signed_in_development;
mod support;
/// The canonical support desk, from the checked-in example.
mod support_desk;
/// Rows of known size read back as exact tenant usage.
mod usage;
/// Hosted verification under contended process memory and its deadline.
mod verification_capacity;
/// Every Verifier action and Run check kind, and every extractable format.
mod verifier_building_blocks;
/// Verifier steps fan out, branch, repeat, and speculate over real Agents.
mod verifier_orchestration;
mod verify_in_real_time;
