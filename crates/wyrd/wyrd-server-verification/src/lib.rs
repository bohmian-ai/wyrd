//! Server-side verification runtime, control plane, hosted execution,
//! external MCP client, and GitHub pull-request admission and delivery
//! orchestration.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_bifrost`], [`wyrd_server_auth`],
//! [`wyrd_server_http`], [`wyrd_server_github`], [`wyrd_server_registry`],
//! [`wyrd_server_analytics`], and [`wyrd_server_gateway`] only.
//! Must compile without platform or inbound MCP.

pub mod approvals;
pub mod authority;
pub mod cache;
mod claims;
pub mod control;
pub mod domain_state;
pub mod drift;
pub mod engines;
pub mod evidence;
pub mod external_mcp;
#[cfg(any(test, feature = "test-support"))]
pub mod fault;
pub mod fitter;
pub mod gateway_caller;
pub mod github_delivery;
pub mod github_pull_requests;
mod group_commit;
pub mod groups;
pub mod health;
mod history;
pub mod hosted;
pub mod inputs;
pub mod leases;
pub mod operators;
pub mod permits;
#[cfg(test)]
mod pg_gateway_tests;
mod prior;
mod published;
pub mod results;
pub mod runner;
pub mod runtime;
pub mod scheduler;
pub mod state;
pub mod submissions;
pub mod telemetry;

pub use control::routes::verification_router;
pub use control::service::{VerificationControl, staging_full};
pub use domain_state::{VerificationState, VerificationStateInner};
pub use external_mcp::ExternalMcp;
pub use gateway_caller::ServerWyrdGatewayCaller;
pub use github_delivery::GithubDeliveries;
pub use github_pull_requests::GithubPullRequests;
#[cfg(any(test, feature = "test-support"))]
pub use history::{DirectHistory, FrameOwner, StoredHistory};
pub use hosted::HostedLimits;
#[cfg(any(test, feature = "test-support"))]
pub use runtime::CapabilityCrash;
pub use runtime::{RuntimeLimits, Verification, VerificationRuntime, encoded_len};
