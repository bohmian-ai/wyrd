//! Server-side governed model gateway: configuration, admission snapshots,
//! invocation, batches, public protocol ingress, accounting, capture, and
//! administration.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_bifrost`], [`wyrd_server_auth`], and
//! [`wyrd_server_http`] only.

pub mod batches;
pub mod capture;
pub mod catalog;
pub mod config;
pub mod ingress;
pub mod invocation;
mod ledger;
mod multipart;
pub mod owner;
#[cfg(test)]
mod pg_administration_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod pg_gateway_support;
#[cfg(test)]
mod pg_invocation_tests;
pub mod recorder;
pub mod routes;
pub mod service;
pub mod snapshots;
pub mod state;
mod telemetry;
pub mod usage;

pub use batches::{BatchAnswer, GatewayBatches};
pub use catalog::GatewayPriceCatalogs;
pub use config::{
    GatewayConfig, GatewayCredentialBinding, GatewayPriceCatalogConfig, VaultBackendConfig,
};
pub use ingress::{anthropic_usage_bound, gateway_ingress_router, google_usage_bound};
pub use invocation::{
    GatewayCallAttribution, GatewayCallRequest, GatewayCallResponse, GatewayInvocation,
};
pub use owner::{Gateway, GatewayBootError};
pub use recorder::GatewayRecorder;
pub use routes::{gateway_router, usage_bound};
pub use service::{GatewayAdministration, invalid, load_governance};
pub use snapshots::GatewaySnapshots;
pub use state::{GatewayState, GatewayStateInner};
pub use usage::GatewayUsage;
pub use wyrd_gateway::{GatewayCredentialSnapshot, GatewayCredentialSource, GatewayTenantSnapshot};
