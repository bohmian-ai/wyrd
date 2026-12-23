//! Server-tier foundation shared across extracted Wyrd server owners.
//!
//! Owns PostgreSQL runtime handles, closed process targets and deployment
//! profiles, scalar request-shaping limits and startup settings, shared metric
//! name constants, and lifecycle-neutral configuration/validation errors.
//! Depends on no other server-tier crate.

pub mod metrics;
pub mod postgres;
pub mod settings;
pub mod target;

pub use postgres::ServerPostgres;
pub use settings::{
    EngineWorker, LimitsConfig, ProductionValidationError, ServerSettings, registry_db_error,
};
pub use target::{
    ConfigError, DEFAULT_BIFROST_DATA_DIR, DeploymentProfile, PEER_SERVER_NAME, ServeMode,
    ServerTarget,
};
