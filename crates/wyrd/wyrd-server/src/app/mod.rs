//! Application composition and process lifecycle.

use std::sync::Arc;

use tracing::info;
use wyrd_telemetry::TelemetryGuard;

use crate::app::metrics::WyrdTelemetryRuntime;
use crate::boot::{BootedServer, StartInputs, production_guards};
use crate::config::{HttpConfig, WyrdServerConfig};
use crate::state::AppState;
use wyrd_server_foundation::ServeMode;

pub mod metrics;
pub mod peer_plane;
/// Plain HTTP serving of an assembled router with graceful shutdown.
pub mod serve;
pub mod server;
pub mod shutdown;
pub mod supervise;
pub mod tls;

pub use serve::serve;
pub use server::{BoundServer, WyrdServer};
#[cfg(any(test, feature = "test-support"))]
pub use tls::PUBLIC_DISPATCH_SPAN;
pub use tls::PublicDispatch;

/// Fallible startup hook invoked once for API-serving targets after transport
/// mode resolution and before production inputs are initialized.
///
/// Returning [`BootExit::Config`] refuses startup with exit code `78` before
/// binding any socket or opening production dependencies.
pub type PublicSetup = fn(&HttpConfig, ServeMode) -> Result<PublicDispatch, BootExit>;

/// Error wrapper used by the server binary's top-level CLI dispatcher.
#[derive(Debug)]
pub enum BootExit {
    /// Configuration loading or production validation failed.
    Config(Box<dyn std::error::Error + Send + Sync>),
    /// Runtime boot or serving failed.
    Other(Box<dyn std::error::Error + Send + Sync>),
}

/// Resolve an optional [`PublicSetup`] hook for the loaded configuration and
/// resolved transport `mode`.
///
/// Targets that do not serve the public API (such as maintenance) skip setup
/// and return `Ok(None)`. When a setup hook is supplied for an API-serving
/// target, it is invoked once with the resolved `mode`, and missing native TLS
/// configuration (`WYRD_SERVER_TLS_DIR`) is refused with [`BootExit::Config`]
/// before production inputs are initialized.
///
/// # Errors
/// Returns [`BootExit::Config`] when `public_setup` rejects the configuration
/// or when a configured public dispatcher lacks native TLS.
fn resolve_public_dispatch(
    config: &WyrdServerConfig,
    mode: ServeMode,
    public_setup: Option<PublicSetup>,
) -> Result<Option<PublicDispatch>, BootExit> {
    if !config.role.serves_api() {
        return Ok(None);
    }
    let Some(setup) = public_setup else {
        return Ok(None);
    };
    let dispatch = setup(&config.http, mode)?;
    if config.http.tls_dir.is_none() {
        return Err(BootExit::Config(
            "configured public request dispatch requires native TLS (WYRD_SERVER_TLS_DIR)".into(),
        ));
    }
    Ok(Some(dispatch))
}

/// Build and run the Wyrd server process for the given transport `mode`.
///
/// `mode` is `None` to use the configured default (`config.serve.mode`), or
/// `Some(_)` to override it (the binary passes the `--mode` flag through here).
/// `parent_committed` reads this process's allocator commitment for the
/// pressure sampler.
///
/// # Errors
/// Returns [`BootExit::Config`] on configuration or guard failures, and
/// [`BootExit::Other`] on runtime boot or serving failures.
pub async fn run(mode: Option<ServeMode>, parent_committed: fn() -> u64) -> Result<(), BootExit> {
    Box::pin(run_with_public_setup(mode, parent_committed, None)).await
}

/// Build and run the Wyrd server process with an optional [`PublicSetup`] hook
/// evaluated once after mode resolution and before production inputs start.
///
/// # Errors
/// Returns [`BootExit::Config`] when configuration loading, `public_setup`, or
/// native TLS validation fails, and [`BootExit::Other`] on runtime boot or
/// serving failures.
pub(crate) async fn run_with_public_setup(
    mode: Option<ServeMode>,
    parent_committed: fn() -> u64,
    public_setup: Option<PublicSetup>,
) -> Result<(), BootExit> {
    let config = WyrdServerConfig::load().map_err(|e| BootExit::Config(Box::new(e)))?;
    production_guards(&config);

    let mode = mode.unwrap_or(config.serve.mode);
    let public_dispatch = resolve_public_dispatch(&config, mode, public_setup)?;

    let telemetry_runtime =
        WyrdTelemetryRuntime::install(config.telemetry.clone(), config.metrics.benchmark_snapshot)
            .map_err(|error| BootExit::Other(Box::new(error)))?;
    let telemetry: Arc<TelemetryGuard> = telemetry_runtime.guard();
    let metrics = config.metrics.enabled.then(|| telemetry_runtime.metrics());
    info!(
        service.name = config
            .telemetry
            .service_name
            .as_deref()
            .unwrap_or("wyrd-server"),
        "wyrd-server starting"
    );

    // `coordination_runtime` and `compaction_runtime` are the sole owners of
    // the dedicated Scribe and Forge executors. They are bound here, outside
    // the serving future, so they outlive both the Bifrost drain that
    // `BoundServer::run` performs and the supervised Forge worker, and are
    // released only once serving has returned. Their drops are non-blocking,
    // which is required because this frame is inside `#[tokio::main]`.
    let inputs = StartInputs::production(&config, parent_committed)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    let BootedServer {
        state,
        coordination_runtime,
        data_root: _data_root,
        workers,
        compaction_runtime,
    } = AppState::start(&config, inputs)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;

    // Every target, including the public-listener-free Forge maintenance
    // target, is served by the one supervised owner.
    state
        .bifrost
        .node_id()
        .ok_or_else(|| BootExit::Other("configured Bifrost node identity is unavailable".into()))?;
    let result = workers
        .into_iter()
        .fold(
            WyrdServer::new_with_metrics(config, state, metrics)
                .map_err(|e| BootExit::Other(Box::new(e)))?,
            |server, (name, worker)| server.spawn_worker(name, worker),
        )
        .with_public_dispatch(public_dispatch)
        .serve(mode)
        .await;

    drop(compaction_runtime); // release Forge compaction threads after supervision drains
    drop(coordination_runtime); // release Scribe coordination threads after drain
    drop(telemetry); // flush OTLP exporters after serving stops
    drop(telemetry_runtime);
    result
}

#[cfg(test)]
/// Static composition assertions that keep Forge ownership in the one serving owner.
mod tests {
    /// The compaction runtime outlives every path that supervises Forge work.
    ///
    /// The owner's drop detaches its threads instead of joining them, so a
    /// runner that has written output objects and is about to Prepare its
    /// operation would be abandoned mid-flight if the executor were released
    /// first. Ownership therefore sits outside the serving future in `run`, and
    /// the release must be sequenced strictly after serving — which is the
    /// frame every target drains its supervision inside.
    ///
    /// # Panics
    ///
    /// Panics when the owner is bound inside the serving future, released
    /// before serving returns, or released after the Scribe coordination
    /// runtime it must precede.
    #[test]
    fn forge_runtime_lives_until_worker_supervision_drains() {
        let production = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("application module has production source before tests");

        let bind = production
            .find("compaction_runtime,\n    } = AppState::start(")
            .expect("run binds the compaction runtime out of BootedServer");
        let serve = production
            .find("let result = workers")
            .expect("run serves after binding its runtimes");
        let release = production
            .find("drop(compaction_runtime);")
            .expect("run releases the compaction runtime");
        let coordination = production
            .find("drop(coordination_runtime);")
            .expect("run releases the coordination runtime");

        assert!(
            bind < serve,
            "the executor must be owned outside the serving future, not inside it"
        );
        assert!(
            serve < release,
            "serving — which drains Forge supervision — must return before release"
        );
        assert!(
            release < coordination,
            "Forge threads release before the Scribe coordination threads they may still call"
        );
        assert!(
            production[serve..release].contains(".await"),
            "the release must follow an awaited serving frame, not a detached spawn"
        );
        assert_eq!(
            production.matches("drop(compaction_runtime);").count(),
            1,
            "exactly one release site keeps the ordering above auditable"
        );

        // The harness that composes the same graph honours the same ordering by
        // owning the runtime for the whole server lifetime.
        let harness = include_str!("../../../wyrd-testing/src/server.rs");
        assert!(
            harness.contains("_compaction_runtime: wyrd_server_bifrost::ForgeCompactionRuntime"),
            "the test harness must retain the executor for the server's lifetime"
        );
    }

    /// Every target is served by one owner with one Forge worker and one
    /// scheduler construction path.
    ///
    /// Every Forge loop is owned by exactly one restarting supervisor whose
    /// constructor is that single path, so a restarted instance is the same
    /// boot-composed worker rather than a second owner.
    ///
    /// # Panics
    ///
    /// Panics when a composition site gains a second construction path, loses
    /// its restarting owner, or supervises a Forge loop as process-terminal.
    #[test]
    fn process_role_composition_has_one_forge_owner() {
        let production_runner = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("application module has production source before tests");
        assert!(
            !production_runner.contains("spawn_forge_worker(")
                && !production_runner.contains("restarting_worker("),
            "the process entry must not own a second Forge composition"
        );
        let boot = include_str!("../boot/mod.rs");
        let compose = include_str!("../../../wyrd-server-bifrost/src/compose.rs");
        assert_eq!(
            [boot, compose].map(|source| source.matches("ForgeWorker::new(").count()),
            [0, 1],
            "boot must construct the Forge worker exactly once, in its Bifrost composition"
        );
        assert!(
            compose.contains("node_id.as_uuid()"),
            "normal ForgeWorker construction must use the boot-resolved physical identity"
        );

        let server = include_str!("server.rs");
        assert!(
            server.contains("contains(&BifrostRuntimeRole::ForgeWorker)"),
            "the Forge worker must be composed only where the target selects it"
        );
        assert_eq!(
            server.matches("spawn_maintenance_scheduler(").count(),
            1,
            "API roles must retain one supervised Forge scheduler"
        );
        assert_eq!(
            server.matches("spawn_forge_worker(").count(),
            1,
            "the serving owner composes exactly one Forge worker"
        );

        // Each construction above is the one constructor its restarting owner
        // calls again after a failure, so a restart rebuilds from the same
        // boot-composed worker (and its boot-resolved identity) rather than
        // from a second construction path.
        let owners = ["\"forge_worker\",", "\"maintenance_scheduler\","];
        assert_eq!(
            server.matches("restarting_worker(").count(),
            owners.len(),
            "each Forge loop has exactly one restarting owner"
        );
        for owner in owners {
            assert_eq!(
                server.matches(owner).count(),
                1,
                "{owner} must own its Forge loop exactly once"
            );
        }
        assert!(
            !server.contains("TaskId::Worker(\"forge_worker\")")
                && !server.contains("TaskId::Worker(\"maintenance_scheduler\")"),
            "a Forge loop must not be supervised as a process-terminal task"
        );
    }

    /// `resolve_public_dispatch` invokes `PublicSetup` once with the resolved
    /// mode on API-serving targets (including `worker`), skips setup on
    /// maintenance, propagates setup refusal as `BootExit::Config`, and
    /// refuses missing native TLS even on loopback.
    ///
    /// # Panics
    /// Panics when setup call count, resolved mode, refusal classification, or
    /// TLS enforcement diverges from the contract.
    #[test]
    fn resolve_public_dispatch_enforces_target_mode_refusal_and_tls() {
        use std::ops::ControlFlow;
        use std::path::PathBuf;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::{BootExit, resolve_public_dispatch};
        use crate::config::WyrdServerConfig;
        use wyrd_server_foundation::{ServeMode, ServerTarget};

        /// Invocation counter observed by `record_setup` and `refuse_setup`.
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        /// Most recent [`ServeMode`] passed into `record_setup`.
        static SEEN_MODE: Mutex<Option<ServeMode>> = Mutex::new(None);
        /// Serializes test assertions sharing `CALLS` and `SEEN_MODE`.
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = TEST_LOCK.lock().expect("test lock");

        let record_setup: super::PublicSetup = |_http, mode| {
            CALLS.fetch_add(1, Ordering::Relaxed);
            *SEEN_MODE.lock().expect("mode lock") = Some(mode);
            Ok(|_, _, _| ControlFlow::Continue(()))
        };
        let refuse_setup: super::PublicSetup = |_http, _mode| {
            CALLS.fetch_add(1, Ordering::Relaxed);
            Err(BootExit::Config("origin mismatch".into()))
        };

        // 1. Default (None) setup allows loopback without TLS.
        let mut config = WyrdServerConfig::default();
        config.http.tls_dir = None;
        assert!(
            resolve_public_dispatch(&config, ServeMode::Both, None)
                .expect("default dispatch allows loopback")
                .is_none()
        );

        // 2. Maintenance target skips setup completely, even without TLS.
        CALLS.store(0, Ordering::Relaxed);
        config.role = ServerTarget::BifrostMaintenance;
        assert!(
            resolve_public_dispatch(&config, ServeMode::Both, Some(refuse_setup))
                .expect("maintenance skips public setup")
                .is_none()
        );
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);

        // 3. API-serving targets (combined and worker) invoke setup once with
        //    the resolved mode and require native TLS.
        for (role, mode) in [
            (ServerTarget::Combined, ServeMode::Http),
            (ServerTarget::Worker, ServeMode::Grpc),
        ] {
            CALLS.store(0, Ordering::Relaxed);
            *SEEN_MODE.lock().expect("mode lock") = None;
            config.role = role;
            config.http.tls_dir = Some(PathBuf::from("/run/wyrd/tls"));
            assert!(
                resolve_public_dispatch(&config, mode, Some(record_setup))
                    .expect("configured API target with TLS succeeds")
                    .is_some()
            );
            assert_eq!(CALLS.load(Ordering::Relaxed), 1);
            assert_eq!(*SEEN_MODE.lock().expect("mode lock"), Some(mode));
        }

        // 4. Setup refusal propagates BootExit::Config.
        CALLS.store(0, Ordering::Relaxed);
        config.role = ServerTarget::Combined;
        config.http.tls_dir = Some(PathBuf::from("/run/wyrd/tls"));
        let err = resolve_public_dispatch(&config, ServeMode::Both, Some(refuse_setup))
            .expect_err("setup refusal prevents startup");
        assert!(matches!(err, BootExit::Config(_)));
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);

        // 5. Missing native TLS on loopback fails with BootExit::Config.
        CALLS.store(0, Ordering::Relaxed);
        config.http.tls_dir = None;
        let err = resolve_public_dispatch(&config, ServeMode::Both, Some(record_setup))
            .expect_err("missing TLS must fail when public dispatch is configured");
        assert!(matches!(err, BootExit::Config(_)));
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    }
}
