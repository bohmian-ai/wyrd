//! Wyrd server composition root: boot, configuration, lifecycle, health,
//! `AppState`, router composition, gRPC/OTLP ingress assembly, and embedded SPA.

pub mod app;
pub mod boot;
pub mod components;
pub mod config;
pub mod grpc;
pub mod http;
pub mod state;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(feature = "test-support")]
pub use app::metrics::install_capture_runtime;
pub use app::metrics::{TelemetryRuntimeError, WyrdTelemetryRuntime};
pub use app::{BootExit, BoundServer, WyrdServer, run, serve};
pub use boot::{
    BootedServer, ServerBootError, StartInputs, check_card_recovery_pool, spawn_storage_sweeper,
};
pub use config::WyrdServerConfig;
pub use http::build_router;
pub use state::AppState;
