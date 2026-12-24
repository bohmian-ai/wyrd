//! Platform control plane: the tenant directory and its lifecycle.
//!
//! This plane manages tenants; it never reaches inside one. Its routes are
//! reachable only with a platform session, and its decisions are recorded in
//! the transaction that acts on them.
//!
//! `credentials` administers the secrets that authenticate a platform
//! principal, so the deployment root can be rotated through Wyrd rather than
//! through the database.
//!
//! `identity` adds the optional federated way in: the deployment's one OIDC
//! connection, the humans registered against it, and their login. It never
//! replaces the global credential, so losing the provider costs the deployment
//! nothing but individual sign-in.
//!
//! `console` is the platform console's browser-session boundary: platform-user
//! password sign-in, session reads and logout under `/platform/browser`.
//!
//! `benchmark`, built only with the `bench` feature, lets a benchmark stage
//! and publish this replica's Scribe on request.
//!
//! `stored_secrets` runs the explicit wrapping-key maintenance pass over
//! every recoverable stored secret.
//!
//! `reservations` lets an operator reserve a workspace for an invited first
//! administrator without receiving a credential or joining it.
//!
//! `telemetry` serves fleet metrics and the deployment's own sampled server
//! diagnostics to platform administrators, never tenant telemetry.
//!
//! `builtins` gives every tenant the canonical Bifrost built-in tables at
//! provisioning and reconciles them for active tenants at startup.

#[cfg(feature = "bench")]
pub mod benchmark;
pub mod builtins;
pub mod console;
pub mod credentials;
pub mod identity;
pub mod provisioning;
pub mod recovery;
pub mod reservations;
pub mod routes;
pub mod social;
pub mod stored_secrets;
pub mod telemetry;

pub use console::platform_console_router;
pub use credentials::platform_credentials_router;
pub use identity::{platform_identity_router, platform_login_router};
pub use reservations::platform_reservations_router;
pub use routes::{platform_auth_router, platform_router};
pub use social::platform_social_router;
pub use stored_secrets::platform_stored_secrets_router;
pub use telemetry::platform_telemetry_router;
