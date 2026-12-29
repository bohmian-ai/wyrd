//! Wyrd server composition root: boot, configuration, lifecycle, health,
//! `AppState`, router composition, gRPC/OTLP ingress assembly, and embedded SPA.

pub mod allocator;
pub mod app;
pub mod boot;
pub mod command;
pub mod components;
pub mod config;
pub mod grpc;
pub mod http;
pub mod state;

#[cfg(test)]
pub(crate) mod test_support;

pub use allocator::{ProcessMemory, ServerAllocator};
#[cfg(feature = "test-support")]
pub use app::metrics::install_capture_runtime;
pub use app::metrics::{TelemetryRuntimeError, WyrdTelemetryRuntime};
#[cfg(any(test, feature = "test-support"))]
pub use app::tls::PUBLIC_DISPATCH_SPAN;
pub use app::{BootExit, BoundServer, PublicDispatch, PublicSetup, WyrdServer, run, serve};
pub use boot::{
    BootedServer, ServerBootError, StartInputs, check_card_recovery_pool, spawn_storage_sweeper,
};
pub use config::WyrdServerConfig;
pub use http::build_router;
pub use state::AppState;
pub use wyrd_server_foundation::ServeMode;
