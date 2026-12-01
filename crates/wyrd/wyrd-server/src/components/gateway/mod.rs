//! Tenant gateway administration.
//!
//! [`GatewayAdministration`] owns every credential, deployment, and policy
//! operation: typed authorization with decision audit, tenant-scoped RLS
//! transactions, lifecycle rules, and redacted views.
//! HTTP handlers and MCP tools are thin projections of its methods.
//! [`GatewayAdministration::snapshot`] hands the gateway runtime one immutable,
//! statement-consistent view of the tenant configuration per admission,
//! cached per tenant by [`GatewaySnapshots`] until an administrator changes it.

mod api_keys;
mod batches;
mod caller;
mod capture;
mod catalog;
pub(crate) mod ingress;
mod invocation;
mod ledger;
mod multipart;
mod owner;
#[cfg(test)]
mod pg_administration_tests;
#[cfg(test)]
mod pg_invocation_tests;
mod recorder;
pub(crate) mod routes;
mod service;
mod snapshots;
mod telemetry;
mod usage;

pub(crate) use api_keys::GatewayApiKeys;
pub use batches::{BatchAnswer, GatewayBatches};
pub(crate) use caller::ServerWyrdGatewayCaller;
pub use capture::CallCapture;
#[cfg(test)]
pub(crate) use capture::{recording, tests as capture_tests};
pub use catalog::GatewayPriceCatalogs;
pub use ingress::gateway_ingress_router;
pub use invocation::{
    GatewayCallAttribution, GatewayCallContext, GatewayCallRequest, GatewayCallResponse,
    GatewayInvocation,
};
pub use owner::Gateway;
pub use recorder::GatewayRecorder;
pub use routes::gateway_router;
pub use service::GatewayAdministration;
pub(crate) use service::invalid;
pub(crate) use service::load_governance;
pub(crate) use snapshots::CARD_CHANNEL;
pub use snapshots::GatewaySnapshots;
pub use usage::GatewayUsage;
pub use wyrd_gateway::{GatewayCredentialSnapshot, GatewayCredentialSource, GatewayTenantSnapshot};
