//! Shared Wyrd integration-test harness.

pub mod bifrost;
/// A loopback billing authority for hosted subscription journeys.
pub mod billing;
pub mod gateway_capture;
pub mod gateway_harness;
/// A loopback GitHub for GitHub App connection journeys.
pub mod github;
pub mod human_login;
pub mod interleaving;
pub mod keys;
pub mod listener_stall;
pub mod lock_waits;
pub mod oidc_fixture;
pub mod principal;
pub mod request_gate;
pub mod server;
pub mod server_journeys;
pub mod time;
pub mod verification;

#[cfg(feature = "bench")]
pub use wyrd_capacity::{capacity, experiment, profile, release_server};
pub use wyrd_dev_fixtures::{kms, logs, metrics, statements};

pub use oidc_fixture::{
    DiscoveryFixture, KeycloakAdmin, LoginResult, OidcIssuerFixture, provider_sign_in,
};
pub use principal::Bootstrap;
pub use server::{
    OracleRuntimeInspection, StoppedServer, WyrdTestServer, WyrdTestServerBuilder,
    WyrdTestServerError, built_wyrd_server_bin, reserve_loopback_addr,
    server_postgres_from_fixture,
};
pub use statements::StatementCapture;
pub use time::ClockHandle;
/// Isolated empty database for a test that runs a deployment's own migration,
/// projected to the Python SDK's testing module.
pub use wyrd_dev_fixtures::pg::UnmigratedDatabase;
/// Shared social provider endpoints a test server may point at local fakes.
pub use wyrd_server::config::SocialConfig;
