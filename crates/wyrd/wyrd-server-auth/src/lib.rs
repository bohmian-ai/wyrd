//! Server-side authentication, authorization, tenant resource policies, and
//! operator credential operations.
//!
//! This crate houses three independent lower-level owners that server domains
//! consume before platform and verification separate:
//!
//! 1. **Authentication and authorization** ([`ServerAuth`], [`AuthHandles`],
//!    [`Caller`], [`PlatformCaller`], [`AuthenticatedPrincipal`],
//!    [`GatewayApiKeys`], [`TokenGrants`], [`SystemReadAuthority`], [`audit`],
//!    [`cookies`], [`principals`], [`token`]).
//! 2. **Tenant resource policies** ([`tenant_policy::TenantPolicies`]).
//! 3. **Operator credentials** ([`operators::OperatorSecrets`]).
//!
//! All three stay free of Axum routing and HTTP response rendering so
//! non-HTTP domains and protocol adapters depend on them without pulling in
//! the HTTP layer.

pub mod api_keys;
pub mod audit;
pub mod caller;
pub mod cookies;
pub mod errors;
pub mod grants;
pub mod operators;
pub mod platform;
pub mod principal;
pub mod principals;
pub mod source;
pub mod state;
pub mod system_read;
pub mod tenant_policy;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod token;

pub use api_keys::{CARD_CHANNEL, GatewayApiKeys};
pub use caller::Caller;
pub use operators::{OperatorSecrets, SecretIdentity};
pub use platform::PlatformCaller;
pub use principal::AuthenticatedPrincipal;
pub use source::TrustedIngress;
pub use state::{AuthHandles, ServerAuth};
pub use system_read::{SystemReadAuthority, SystemReadAuthorityError};
pub use tenant_policy::{BudgetDecision, POLICY_CHANNEL, TenantBudgets, TenantPolicies};
pub use wyrd_auth::authority::StreamAuthority;
pub use wyrd_auth::{
    card_scope as auth_card_scope, exchange_api_key, issue_api_key, pg_resolvers, refresh, roles,
    seed,
};
