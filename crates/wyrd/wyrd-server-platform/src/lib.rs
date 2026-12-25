//! Server-side platform administration, tenant provisioning, identity/SSO/OAuth
//! flows, principals, operator connections, tenant policy routes, and fleet
//! telemetry.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`],
//! [`wyrd_server_outbox`], [`wyrd_server_bifrost`], [`wyrd_server_auth`],
//! [`wyrd_server_http`], and [`wyrd_server_gateway`] only. Must compile
//! without registry, github, analytics, verification, or inbound MCP.

pub mod admin;
pub mod auth;
pub mod operators;
#[cfg(test)]
mod pg_gateway_tests;
pub mod platform;
pub mod principals;
pub mod state;
pub mod tenant_policy;

pub use admin::{admin_router, identity_router};
pub use auth::routes::auth_router;
pub use operators::{OperatorConnectionControl, operator_connections_router};
#[cfg(feature = "bench")]
pub use platform::benchmark::platform_benchmark_router;
pub use platform::builtins::BuiltinTables;
pub use platform::console::platform_console_router;
pub use platform::credentials::platform_credentials_router;
pub use platform::identity::{
    platform_administrator_grant, platform_identity_router, platform_login_router,
    platform_root_grant,
};
pub use platform::provisioning::{HumanOwner, LocalAdmin, ProvisionError, TenantProvisioning};
pub use platform::recovery::TenantRecovery;
pub use platform::reservations::platform_reservations_router;
pub use platform::routes::{platform_auth_router, platform_router};
pub use platform::social::platform_social_router;
pub use platform::stored_secrets::{StoredSecretMaintenance, platform_stored_secrets_router};
pub use platform::telemetry::{PlatformTelemetry, platform_telemetry_router};
pub use principals::access::permissions_catalog_router;
pub use principals::routes::principals_router;
pub use state::{PlatformState, PlatformStateInner};
pub use tenant_policy::{
    BillingSettings, SubscriptionMeter, Subscriptions, WorkspaceDeletions,
    platform_deletion_router, platform_tenant_policy_router, reconcile_subscriptions,
    subscription_notice_router, subscription_reconcile_worker, subscription_router,
    tenant_policy_router, workspace_deletion_router, workspace_deletion_worker,
};
