//! Platform-scoped queries for `platform.*` tables.
//!
//! `tenant_resolver` answers the pre-tenant slug lookup through
//! `platform.resolve_tenant_by_slug` on the operator pool, reached only via
//! `WyrdPostgres::resolve_tenant_slug`. Other modules in this tree are for
//! audited platform-admin reads and writes and take the operator pool or its
//! audited `TenantConn`.
//!
//! `gateway_prices` stores the deployment-wide Gateway price catalog revisions.
//!
//! `principals`, `credentials`, and `principal_grants` own the deployment's
//! administrative identity: a durable principal, the credentials that
//! authenticate it, and the grants that authorize it, kept as three separate
//! concerns so rotating a credential never disturbs identity or authority.
//!
//! `identity` adds the optional federated way in: the one deployment-owned OIDC
//! connection, its login state, and the durable `(issuer, subject)` pin that
//! resolves a human to an existing platform principal. It never creates one.
//!
//! `console` holds platform-user passwords and the platform browser sessions
//! the console signs in to.
//!
//! `social` holds the shared Google and GitHub.com sign-in clients, their
//! operator test transactions, and the deployment's login settings.
//!
//! `provisioning` owns the durable stages that admit a tenant, so a failure at
//! any one of them leaves the directory entry failed rather than half-admitted.

pub mod console;
pub mod credentials;
pub mod discovery;
pub mod gateway_prices;
pub mod identity;
pub mod principal_grants;
pub mod principals;
pub mod provisioning;
pub mod signup;
pub mod social;
pub mod tenant_resolver;
pub mod tenants;
