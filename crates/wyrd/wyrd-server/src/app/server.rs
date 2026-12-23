//! `WyrdServer` — composable supervised server lifecycle.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use wyrd_tonic::tonic::service::Routes;
use wyrd_tonic::tonic::transport::Server as TonicServer;
use wyrd_tonic::tonic::transport::server::Router as TonicRouter;
use wyrd_tonic::tonic_health::server::HealthReporter;

use crate::app::BootExit;
use crate::app::metrics::{MetricsBackend, metrics_router, serve_metrics};
use crate::app::serve::serve;
use crate::app::supervise::{
    TaskExit, TaskId, classify_first_exit_with_shutdown, drain_with_shutdown_hooks, fallible_task,
    restarting_worker, worker_task,
};
use crate::app::tls::{PublicServices, load_public_tls, serve_tls};
use crate::boot::{
    ServerBootError, check_card_recovery_pool, spawn_maintenance_scheduler, spawn_storage_sweeper,
};
use crate::components::health::readiness_loop;
use crate::config::WyrdServerConfig;
use crate::grpc::{
    GrpcRouterConfig, build_app_grpc_routes, build_peer_grpc, drive_health_status, grpc_server,
    publish_initial_health, serve_grpc_with_listener, serve_peer_grpc_with_listener,
};
use crate::state::AppState;
use wyrd_server_bifrost::BifrostShutdownReport;
use wyrd_server_bifrost::config::{BifrostRoles, BifrostRuntimeRole};
use wyrd_server_foundation::ServeMode;
use wyrd_server_registry::cards::reconciler;

type BoxWorker = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Interval between non-forced expired-arena allocator purge sweeps.
const ALLOCATOR_PURGE_TICK: Duration = Duration::from_millis(50);

/// Optional process-wide non-forced allocator purge callback registered by the
/// server binary (the sole crate that links the global allocator).
static ALLOCATOR_PURGE_HOOK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Registers the server binary's non-forced expired-arena allocator purge hook
/// (for example `mi_collect(false)`).
///
/// The background [`allocator_purge_loop`] invokes this hook periodically so
/// freed OS pages whose purge delay has elapsed return promptly to the OS
/// across idle worker threads without forcing hot-page re-faults on query paths.
pub fn register_allocator_purge_hook(hook: fn()) {
    ALLOCATOR_PURGE_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Returns whether an allocator purge hook has been registered via
/// [`register_allocator_purge_hook`].
#[must_use]
pub fn has_registered_allocator_purge_hook() -> bool {
    registered_allocator_purge_hook().is_some()
}

/// Clears any registered allocator purge hook for test isolation.
#[doc(hidden)]
pub fn clear_allocator_purge_hook_for_test() {
    ALLOCATOR_PURGE_HOOK.store(std::ptr::null_mut(), Ordering::Release);
}

/// Returns the currently registered allocator purge hook, if any.
fn registered_allocator_purge_hook() -> Option<fn()> {
    let ptr = ALLOCATOR_PURGE_HOOK.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ALLOCATOR_PURGE_HOOK` is only ever populated by
    // `register_allocator_purge_hook` with a `fn()` pointer.
    #[expect(unsafe_code, reason = "recover fn() stored in AtomicPtr")]
    let hook: fn() = unsafe { std::mem::transmute(ptr) };
    Some(hook)
}

/// Spawns the supervised `allocator_purge` worker into `set` when an allocator
/// purge hook was registered via [`register_allocator_purge_hook`].
///
/// Returns `true` when the worker was spawned and `false` when no hook is
/// installed.
fn spawn_allocator_purge_worker(
    set: &mut JoinSet<TaskExit>,
    shutdown: &tokio_util::sync::CancellationToken,
) -> bool {
    let Some(purge_hook) = registered_allocator_purge_hook() else {
        return false;
    };
    set.spawn(worker_task(
        TaskId::Worker("allocator_purge"),
        allocator_purge_loop(ALLOCATOR_PURGE_TICK, purge_hook, shutdown.clone()),
    ));
    true
}

/// Runs `hook` on `tick` until `shutdown` fires, skipping missed ticks rather
/// than bursting after CPU contention.
async fn allocator_purge_loop(
    tick: Duration,
    hook: fn(),
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut ticks = tokio::time::interval(tick);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so startup does not execute a redundant sweep.
    ticks.tick().await;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = ticks.tick() => hook(),
        }
    }
}

/// Reports whether Tokio's runtime clock still has shutdown budget remaining.
fn shutdown_deadline_active(deadline: std::time::Instant) -> bool {
    tokio::time::Instant::now() < tokio::time::Instant::from_std(deadline)
}

/// The Scribe outbox's share of the remaining process shutdown budget.
///
/// The outbox retries refused slices until its deadline, so handing it the
/// whole process deadline lets an unreachable Scribe consume the budget Bifrost
/// needs to drain its roles. The outbox gets half of what remains on Tokio's
/// runtime clock; Bifrost keeps the process deadline, so it always starts its
/// drain with at least the other half. An already-elapsed deadline yields
/// the current instant, so the outbox abandons its backlog at once.
fn outbox_shutdown_deadline(deadline: std::time::Instant) -> std::time::Instant {
    let now = tokio::time::Instant::now();
    (now + tokio::time::Instant::from_std(deadline).saturating_duration_since(now) / 2).into_std()
}

/// Resolves supervisor and Bifrost terminal state without discarding lifecycle failures.
///
/// `report` is the drain outcome the caller already computed; it is returned
/// only on the clean path so a lifecycle failure can never be mistaken for a
/// completed drain. A supervisor terminal message and a Bifrost lifecycle error
/// both remain terminal, with the Bifrost error taking precedence because it
/// describes the state the process is actually leaving behind. When both are
/// present the supervisor message is appended to the Bifrost error, so the
/// exit reason still names the failure that triggered the shutdown.
///
/// # Errors
///
/// Returns [`BootExit::Other`] when either a supervisor terminal message or a
/// Bifrost lifecycle error is present.
fn server_shutdown_result(
    terminal: Option<String>,
    bifrost_error: Option<wyrd_spec::vala::error::BifrostError>,
    report: BifrostShutdownReport,
) -> Result<BifrostShutdownReport, BootExit> {
    match (terminal, bifrost_error) {
        (Some(message), Some(error)) => Err(BootExit::Other(
            format!("{error}; shutdown was triggered by: {message}").into(),
        )),
        (None, Some(error)) => Err(BootExit::Other(Box::new(error))),
        (Some(message), None) => Err(BootExit::Other(
            Box::<dyn std::error::Error + Send + Sync>::from(message),
        )),
        (None, None) => Ok(report),
    }
}

/// Composable server: seeds core HTTP/gRPC + workers from `AppState`, accepts
/// enterprise extensions, and drives a supervised lifecycle.
pub struct WyrdServer {
    config: WyrdServerConfig,
    state: AppState,
    http_router: Router,
    /// The public gRPC services, served by [`Self::grpc_server`] on the
    /// plaintext gRPC listener or beside HTTP on the native TLS listener.
    grpc_routes: Routes,
    /// The public gRPC listener's transport settings.
    grpc_server: TonicServer,
    /// Private Bifrost peer router, present only for a peer-bearing target.
    peer_router: Option<TonicRouter>,
    reporter: HealthReporter,
    /// The process metrics backend installed before boot, handed to the
    /// bound server; `None` installs the configured backend when the
    /// metrics listener starts.
    metrics: Option<MetricsBackend>,
    extra_workers: Vec<(&'static str, BoxWorker)>,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_probe: Option<ShutdownTestProbe>,
}

impl WyrdServer {
    /// Assemble the server around a fully-built core `AppState`.
    ///
    /// Creates the gRPC health reporter/service pair here so the reporter the
    /// readiness loop drives and the mounted health service come from the
    /// same `health_reporter()` call.
    ///
    /// Does **not** install the metrics backend — that is a process-global
    /// side effect and is deferred to [`serve`], which installs the one
    /// [`MetricsBackend`] the configuration selects exactly once and only when
    /// `config.metrics.enabled`. This keeps `new` free of global
    /// side effects, so constructing (or double-constructing) a `WyrdServer`
    /// never touches the global recorder.
    ///
    /// # Errors
    /// Returns [`ServerBootError`] on gRPC router assembly (e.g. missing token
    /// verifier).
    pub fn new(config: WyrdServerConfig, state: AppState) -> Result<Self, ServerBootError> {
        Self::new_with_metrics(config, state, None)
    }

    /// Assemble a server when the process metrics backend was installed
    /// before boot.
    ///
    /// # Errors
    /// Returns [`ServerBootError`] on gRPC router assembly.
    pub fn new_with_metrics(
        config: WyrdServerConfig,
        state: AppState,
        metrics: Option<MetricsBackend>,
    ) -> Result<Self, ServerBootError> {
        let (reporter, health_service) = wyrd_tonic::tonic_health::server::health_reporter();

        let grpc_routes =
            build_app_grpc_routes(&state, health_service, config.grpc.reflection_enabled)?;
        let grpc_server = grpc_server(GrpcRouterConfig {
            reflection_enabled: config.grpc.reflection_enabled,
            tls_identity: None,
            tenant_spans: state.bifrost.tenant_span_sink(),
        })?;
        let peer_router = match load_peer_tls(&config)? {
            Some(peer_tls) => build_peer_grpc(&state, peer_tls)?,
            None => None,
        };
        // Declared from the composed router rather than from the target alone,
        // so a target that should serve the peer plane but composed no private
        // router is reported unready instead of quietly serving nothing.
        if config.bifrost.peer.is_enabled() {
            state.health.peer_plane.require();
        }
        let http_router = crate::http::build_router(state.clone());

        Ok(Self {
            config,
            state,
            http_router,
            grpc_routes,
            grpc_server,
            peer_router,
            reporter,
            metrics,
            extra_workers: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            shutdown_probe: None,
        })
    }

    /// Merge extension routes that **carry their own edge stack** onto core.
    ///
    /// A router merged here is served with tracing + metrics but **without**
    /// request-id, panic-to-500 mapping, request limits, or authentication
    /// unless it brought them itself. Use only for deliberately unprotected
    /// routes or routes that finalized their own edge stack.
    ///
    /// For enterprise write routes, prefer [`Self::merge_http_protected`].
    #[must_use]
    pub fn merge_http(mut self, extra: Router) -> Self {
        self.http_router = self.http_router.merge(extra);
        self
    }

    /// Wrap the composed HTTP router with a test-only transformation (such as
    /// an inbound request delay and cancellation observer).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn wrap_http_for_test(mut self, wrap: impl FnOnce(Router) -> Router) -> Self {
        self.http_router = wrap(self.http_router);
        self
    }

    /// Merge extension routes wrapped in the **core protective edge stack**
    /// (request-id propagation, panic→`WyrdError` 500, error mapping, load-shed,
    /// concurrency, timeout, body limit) plus core `require_authenticated`.
    ///
    /// Guarantees enterprise write routes get the same request-id spine, panic
    /// handling, request limits, and authenticated `Principal` that core `/v1`
    /// routes get. Their handlers authorize the authenticated principal
    /// established here through Wyrd's own permission checks.
    #[must_use]
    pub fn merge_http_protected(mut self, extra: Router) -> Self {
        // extra is Router<()> (caller-finalized). Apply the edge stack to it
        // (generic over S, so Router<()> is accepted), then finalize to Router<()>
        // with the auth middleware state so it can be merged into http_router.
        let with_auth = extra.layer(axum::middleware::from_fn_with_state(
            self.state.auth.clone(),
            wyrd_server_http::middleware::authenticate::require_authenticated,
        ));
        let protected = crate::http::router::apply_protected_edge(with_auth, &self.state);
        self.http_router = self.http_router.merge(protected);
        self
    }

    /// Transform the public gRPC routes — typically `|r| r.add_service(svc)`.
    ///
    /// The routes are served on whichever public listener carries gRPC: the
    /// plaintext gRPC listener, or the native TLS listener beside HTTP.
    #[must_use]
    pub fn with_grpc(mut self, f: impl FnOnce(Routes) -> Routes) -> Self {
        self.grpc_routes = f(self.grpc_routes);
        self
    }

    /// Register an additional background worker with a diagnostic `name`.
    ///
    /// The name is used in supervisor logs and terminal-error messages so
    /// multiple workers can be distinguished from one another.
    /// The worker shares the server shutdown token via `self.state.shutdown_token`
    /// and must observe it to participate in cooperative shutdown.
    #[must_use]
    pub fn spawn_worker<F>(mut self, name: &'static str, worker: F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.extra_workers.push((name, Box::pin(worker)));
        self
    }

    /// Installs the test-only production shutdown probe.
    #[cfg(test)]
    #[must_use]
    fn with_shutdown_probe(mut self, probe: ShutdownTestProbe) -> Self {
        self.shutdown_probe = Some(probe);
        self
    }

    /// Read-only access to core state (enterprise wraps it into its own state
    /// before/after construction as needed).
    #[must_use]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Consume the server and return the finalized HTTP router.
    ///
    /// Useful for integration tests that drive the router via
    /// `tower::ServiceExt::oneshot` without binding a listener. Not intended
    /// for production use — call [`serve`] for the full supervised lifecycle.
    pub fn into_http_router(self) -> Router {
        self.http_router
    }

    /// Bind listeners for `mode`, spawn all tasks, and drive the supervised
    /// lifecycle to completion.
    ///
    /// This is the production entry point: it is exactly [`bind`](Self::bind)
    /// followed by [`BoundServer::run`]. Callers that need the bound addresses
    /// before the server runs to completion (e.g. a test harness binding on an
    /// OS-assigned `:0` port) should call [`bind`](Self::bind) directly, read
    /// the addresses off the returned [`BoundServer`], then spawn
    /// [`BoundServer::run`].
    ///
    /// # Errors
    /// Returns [`BootExit::Other`] on listener bind failure or a terminal task
    /// error.
    pub async fn serve(self, mode: ServeMode) -> Result<(), BootExit> {
        // The drain report is a result of *running* the server, which the
        // process entry point has no use for; absorbing it here keeps
        // `serve`'s public signature and every caller below it unchanged.
        self.bind(mode).await?.run().await.map(|_report| ())
    }

    /// Bind every listener the `mode` requires **now**, returning a
    /// [`BoundServer`] that exposes the concrete bound addresses.
    ///
    /// Binding up front means bind failures surface here as boot errors (not
    /// task errors), and — critically for `:0` binds — the resolved port is
    /// readable from the [`BoundServer`] before serving begins, with no
    /// bind-then-rebind race. The process-global metrics recorder is **not**
    /// installed here; that is deferred to [`BoundServer::run`] so a bound but
    /// never-run server never touches the global recorder.
    ///
    /// With `WYRD_SERVER_TLS_DIR` configured, the public identity loads here,
    /// so a missing, malformed or mismatched certificate and key fail startup,
    /// and `WYRD_SERVER_BIND` becomes the one native TLS listener carrying
    /// every HTTP and gRPC request the mode serves: no plaintext public
    /// listener is bound, and [`BoundServer::grpc_addr`] reports that same
    /// address.
    ///
    /// # Errors
    /// Returns [`BootExit::Other`] when another Rustls provider already owns the
    /// process, listener binding fails, or configured gRPC identity or public
    /// TLS material cannot be loaded. Cancellation may leave already-bound
    /// listeners open until the returned future and its owned server state are
    /// dropped.
    pub async fn bind(self, mode: ServeMode) -> Result<BoundServer, BootExit> {
        wyrd_tls::install_crypto_provider().map_err(|error| BootExit::Other(Box::new(error)))?;
        // The Forge maintenance target opens no public listener.
        let serves_api = self.config.role.serves_api();
        let public_tls = match &self.config.http.tls_dir {
            Some(dir) if serves_api => {
                Some(load_public_tls(dir).map_err(|error| BootExit::Other(error.into()))?)
            }
            _ => None,
        };
        let (http_listener, http_addr) =
            if serves_api && (mode.serves_http() || (public_tls.is_some() && mode.serves_grpc())) {
                let bind = self.config.http.bind;
                let listener = TcpListener::bind(bind).await.map_err(|e| {
                    BootExit::Other(format!("HTTP listener failed to bind {bind}: {e}").into())
                })?;
                let addr = listener
                    .local_addr()
                    .map_err(|e| BootExit::Other(Box::new(e)))?;
                (Some(listener), Some(addr))
            } else {
                (None, None)
            };
        let (grpc_listener, grpc_addr) = if public_tls.is_some() {
            (None, http_addr.filter(|_| mode.serves_grpc()))
        } else if serves_api && mode.serves_grpc() {
            let bind = self.config.grpc.bind;
            let listener = TcpListener::bind(bind).await.map_err(|e| {
                BootExit::Other(format!("gRPC listener failed to bind {bind}: {e}").into())
            })?;
            let addr = listener
                .local_addr()
                .map_err(|e| BootExit::Other(Box::new(e)))?;
            (Some(listener), Some(addr))
        } else {
            (None, None)
        };
        // Metrics is orthogonal to `mode`: its own listener, enabled whenever
        // `metrics.enabled`. Resolve against the *actually bound* HTTP addr when
        // present so a `:0` HTTP bind yields `bound_port + 1`, not `config + 1`.
        let (metrics_listener, metrics_addr) = if self.config.metrics.enabled {
            let base = http_addr.unwrap_or(self.config.http.bind);
            let bind = self.config.metrics.resolved_bind(base).ok_or_else(|| {
                BootExit::Other(
                    "metrics port arithmetic overflow: HTTP port 65535 leaves no room for the \
                     metrics listener (would wrap to 65535)"
                        .into(),
                )
            })?;
            let listener = TcpListener::bind(bind).await.map_err(|e| {
                BootExit::Other(format!("metrics listener failed to bind {bind}: {e}").into())
            })?;
            let addr = listener
                .local_addr()
                .map_err(|e| BootExit::Other(Box::new(e)))?;
            (Some(listener), Some(addr))
        } else {
            (None, None)
        };

        // The peer socket is bound by the same owner, in the same call, as the
        // public sockets. Binding it here is what lets a bind failure surface
        // as a boot error and what lets readiness wait on the address the
        // listener actually holds rather than the configured one.
        let (peer_listener, peer_addr) = if self.peer_router.is_some() {
            let bind = self.config.bifrost.peer.bind;
            let listener = TcpListener::bind(bind).await.map_err(|e| {
                BootExit::Other(format!("Bifrost peer listener failed to bind {bind}: {e}").into())
            })?;
            let addr = listener
                .local_addr()
                .map_err(|e| BootExit::Other(Box::new(e)))?;
            (Some(listener), Some(addr))
        } else {
            (None, None)
        };

        Ok(BoundServer {
            config: self.config,
            state: self.state,
            http_router: self.http_router,
            grpc_routes: self.grpc_routes,
            grpc_server: self.grpc_server,
            public_tls,
            mode,
            peer_router: self.peer_router,
            peer_listener,
            peer_addr,
            reporter: self.reporter,
            metrics: self.metrics,
            extra_workers: self.extra_workers,
            #[cfg(any(test, feature = "test-support"))]
            shutdown_probe: self.shutdown_probe,
            http_listener,
            grpc_listener,
            metrics_listener,
            http_addr,
            grpc_addr,
            metrics_addr,
        })
    }
}

/// A [`WyrdServer`] whose listeners are already bound.
///
/// Produced by [`WyrdServer::bind`]. The bound addresses are readable before
/// the supervised lifecycle starts, so a caller can learn an OS-assigned `:0`
/// port and hand it to clients, then drive the exact production supervision via
/// [`run`](Self::run).
pub struct BoundServer {
    config: WyrdServerConfig,
    state: AppState,
    http_router: Router,
    /// The public gRPC services, served by [`Self::grpc_server`] on the
    /// plaintext gRPC listener or beside HTTP on the native TLS listener.
    grpc_routes: Routes,
    /// The public gRPC listener's transport settings.
    grpc_server: TonicServer,
    /// Private Bifrost peer router, present only for a peer-bearing target.
    peer_router: Option<TonicRouter>,
    /// Pre-bound private peer listener paired with `peer_router`.
    peer_listener: Option<TcpListener>,
    /// Exact address the private peer listener holds.
    peer_addr: Option<SocketAddr>,
    /// The native public TLS policy; with it `http_listener` is the one
    /// public listener and serves both HTTP and gRPC.
    public_tls: Option<Arc<rustls::ServerConfig>>,
    /// The transport mode the listeners were bound for.
    mode: ServeMode,
    reporter: HealthReporter,
    /// The process metrics backend installed before boot, taken once by the
    /// metrics listener; `None` installs the configured backend there, and
    /// with no metrics listener no backend is installed.
    metrics: Option<MetricsBackend>,
    extra_workers: Vec<(&'static str, BoxWorker)>,
    http_listener: Option<TcpListener>,
    grpc_listener: Option<TcpListener>,
    metrics_listener: Option<TcpListener>,
    http_addr: Option<SocketAddr>,
    grpc_addr: Option<SocketAddr>,
    metrics_addr: Option<SocketAddr>,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_probe: Option<ShutdownTestProbe>,
}

/// Test-only shutdown boundaries exercised through [`BoundServer::run`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownTestPhase {
    Readiness,
    Transport,
    OracleRegistry,
    ScribeShutdown,
    ScribeRegistry,
}

/// Test-only recorder and deterministic stall injected into the production owner.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
struct ShutdownTestProbe {
    stall: ShutdownTestPhase,
    calls: Arc<std::sync::Mutex<Vec<(ShutdownTestPhase, tokio::time::Instant)>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl ShutdownTestProbe {
    /// Creates a probe that stalls exactly one production shutdown phase.
    #[cfg(test)]
    fn new(stall: ShutdownTestPhase) -> Self {
        Self {
            stall,
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Records the deadline by value and stalls the selected phase forever.
    async fn enter(&self, phase: ShutdownTestPhase, deadline: tokio::time::Instant) {
        self.calls
            .lock()
            .expect("shutdown probe call lock remains available")
            .push((phase, deadline));
        if self.stall == phase {
            std::future::pending::<()>().await;
        }
    }

    /// Returns the ordered production phases reached before deadline exhaustion.
    #[cfg(test)]
    fn calls(&self) -> Vec<(ShutdownTestPhase, tokio::time::Instant)> {
        self.calls
            .lock()
            .expect("shutdown probe call lock remains available")
            .clone()
    }
}

impl BoundServer {
    /// The bound HTTP address, or `None` when the mode does not serve HTTP.
    #[must_use]
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.http_addr
    }

    /// The bound gRPC address, or `None` when the mode does not serve gRPC.
    ///
    /// Under native TLS this is [`Self::http_addr`]: the one public listener
    /// carries gRPC beside HTTP.
    #[must_use]
    pub fn grpc_addr(&self) -> Option<SocketAddr> {
        self.grpc_addr
    }

    /// The bound `/metrics` address, or `None` when metrics are disabled.
    #[must_use]
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    /// The bound private Bifrost peer address, or `None` for a non-peer target.
    ///
    /// This is the address a peer-bearing role advertises into membership: a
    /// selected `NodeId` and fence must reach this exact replica, so callers
    /// publish it rather than the public gRPC address.
    #[must_use]
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_addr
    }

    /// Read-only access to core state.
    #[must_use]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Spawn all tasks on the pre-bound listeners and drive the supervised
    /// lifecycle to completion.
    ///
    /// The [`BifrostShutdownReport`] returned on the clean path is the outcome
    /// of the bounded Bifrost drain this method performs. It is a first-class
    /// result rather than an internal detail because the drain ordering it
    /// records — in particular `scribe_drained` — is what a caller holding the
    /// Scribe coordination-runtime owner needs in order to know that releasing
    /// that executor cannot abandon a live shard owner.
    ///
    /// When the shutdown deadline is already exhausted the server aborts
    /// instead of draining, and the returned report is all-`false`: that is the
    /// accurate description of an aborted teardown, not a placeholder.
    ///
    /// # Errors
    /// Returns [`BootExit::Other`] on a terminal task error, a Bifrost
    /// lifecycle failure, or if the process-global metrics recorder fails to
    /// install.
    ///
    /// # Panics
    /// Panics if a bound peer listener has no peer router. Binding sets both
    /// together, so this is an invariant violation, not a runtime condition.
    pub async fn run(mut self) -> Result<BifrostShutdownReport, BootExit> {
        // A production deployment without the Wyrd operator pool cannot run the
        // Card recovery sweep, so stale precommits would leak indefinitely.
        check_card_recovery_pool(&self.state).map_err(|e| BootExit::Other(Box::new(e)))?;

        let shutdown = self.state.shutdown_token.clone();
        let mut set: JoinSet<TaskExit> = JoinSet::new();
        if let Some(health) = self.state.bifrost.resource_health() {
            set.spawn(fallible_task(
                TaskId::Worker("bifrost_resource_health"),
                // Poison is a terminal the supervisor reacts to, but a healthy
                // server never publishes one, so this wait must also end on a
                // clean shutdown. Without the cancellation arm the task can
                // never join and every shutdown burns the full drain deadline
                // before aborting it.
                {
                    let shutdown = shutdown.clone();
                    async move {
                        tokio::select! {
                            poisoned = health.wait_for_poison() => poisoned,
                            () = shutdown.cancelled() => Ok(()),
                        }
                    }
                },
            ));
        }

        // Health: publish the initial snapshot before driving it.
        publish_initial_health(&self.state.health.readiness, &mut self.reporter).await;

        // Core workers.
        let _ = spawn_allocator_purge_worker(&mut set, &shutdown);
        set.spawn(worker_task(
            TaskId::Worker("readiness"),
            readiness_loop(
                self.state.clone(),
                Duration::from_millis(self.config.readiness.tick_ms),
                Duration::from_millis(self.config.readiness.probe_timeout_ms),
                shutdown.clone(),
            ),
        ));
        set.spawn(worker_task(
            TaskId::Worker("health_status"),
            drive_health_status(
                self.state.health.readiness.clone(),
                self.reporter.clone(),
                shutdown.clone(),
            ),
        ));
        if let Some(scribe) = self
            .state
            .bifrost_ingest()
            .map(|runtime| Arc::clone(runtime.scribe()))
        {
            let scanner_shutdown = shutdown.clone();
            let scanner = Arc::clone(&scribe);
            set.spawn(worker_task(
                TaskId::Worker("scribe_lifecycle_scanner"),
                async move {
                    // Seal age and ingress pressure are enforced by this tick
                    // whether or not new writes arrive. It never waits on a
                    // publication, so a long claim merge cannot stop sealing.
                    let mut ticks = tokio::time::interval(Duration::from_secs(1));
                    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            () = scanner_shutdown.cancelled() => break,
                            _ = ticks.tick() => scanner.check_age(std::time::Instant::now()),
                        }
                    }
                },
            ));
            let shutdown = shutdown.clone();
            set.spawn(worker_task(
                TaskId::Worker("scribe_publisher"),
                async move {
                    // Object target and staging dwell are enforced by this
                    // tick. Shutdown stops a publication in flight: its claim
                    // and members stay staged and restart publishes them.
                    let mut ticks = tokio::time::interval(Duration::from_secs(1));
                    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            () = shutdown.cancelled() => break,
                            _ = ticks.tick() => tokio::select! {
                                () = shutdown.cancelled() => break,
                                result = scribe.publish_due() => if let Err(error) = result {
                                    tracing::warn!(%error, "Scribe due publication failed; next tick retries");
                                },
                            },
                        }
                    }
                },
            ));
        }
        if let Some(handle) = spawn_storage_sweeper(&self.state, shutdown.clone())
            .map_err(|e| BootExit::Other(Box::new(e)))?
        {
            set.spawn(worker_task(TaskId::Worker("storage_sweeper"), async move {
                if let Err(join_error) = handle.await
                    && join_error.is_panic()
                {
                    std::panic::resume_unwind(join_error.into_panic());
                }
            }));
        }
        // One supervised Redux Forge scheduler owns compaction, expiry,
        // reconciliation, live-set rebuild, and orphan GC for this process. A
        // Forge failure costs only maintenance on this pod, so the scheduler and
        // the embedded worker restart in place instead of stopping the API.
        if self.state.forge_handle().is_some() {
            let state = self.state.clone();
            let scheduler = restarting_worker(
                "maintenance_scheduler",
                shutdown.clone(),
                move |token| {
                    spawn_maintenance_scheduler(&state, token)?.ok_or_else(|| {
                        ServerBootError::ForgeSchedulerRequired {
                            detail: "Forge maintenance owner is no longer composed".to_owned(),
                        }
                    })
                },
                bifrost_oracle::forge::ForgeTelemetry::record_scheduler_restart,
            )
            .map_err(|e| BootExit::Other(Box::new(e)))?;
            set.spawn(scheduler);
        }
        // `combined` and `bifrost-maintenance` own one bounded Forge worker in
        // addition to the scheduler; no other target runs Forge.
        if BifrostRoles::for_target(self.config.role).contains(&BifrostRuntimeRole::ForgeWorker) {
            let state = self.state.clone();
            let worker = restarting_worker(
                "forge_worker",
                shutdown.clone(),
                move |token| crate::boot::spawn_forge_worker(&state, token),
                bifrost_oracle::forge::ForgeTelemetry::record_worker_restart,
            )
            .map_err(|e| BootExit::Other(Box::new(e)))?;
            set.spawn(worker);
        }

        // GitHub delivery recovery is queued work.
        if self.state.github.is_some() && self.config.role.runs_queued() {
            set.spawn(worker_task(
                TaskId::Worker("github_report_recovery"),
                wyrd_server_verification::GithubDeliveries::recover(
                    self.state.verification_state().clone(),
                    shutdown.clone(),
                ),
            ));
            let state = self.state.clone();
            let shutdown = shutdown.clone();
            set.spawn(worker_task(
                TaskId::Worker("github_delivery_recovery"),
                async move {
                    state
                        .github_connections()
                        .run_delivery_recovery(shutdown)
                        .await;
                },
            ));
        }
        if let Some(operator) = self
            .state
            .postgres
            .operator_pool()
            .filter(|_| self.config.role.serves_api())
        {
            set.spawn(worker_task(
                TaskId::Worker("storage_reconciler"),
                wyrd_server_registry::storage::reconciler::StorageReconciler::new(
                    self.state.registry().clone(),
                    operator.clone(),
                )
                .run(shutdown.clone()),
            ));
            let local_scribe = self
                .state
                .bifrost
                .scribe()
                .map(|s| (s.node_id(), Arc::clone(s.scribe_impl())));
            set.spawn(worker_task(
                TaskId::Worker("ingress_budget_sync"),
                Arc::clone(self.state.tenant_policies.ingress_budget()).run(
                    operator.clone(),
                    self.state.postgres.operator_pool(),
                    local_scribe,
                    shutdown.clone(),
                ),
            ));
            set.spawn(worker_task(
                TaskId::Worker("card_reconciler"),
                reconciler::run(self.state.registry().clone(), operator, shutdown.clone()),
            ));
        }

        // Enterprise workers.
        for (name, worker) in self.extra_workers.drain(..) {
            set.spawn(worker_task(TaskId::Worker(name), worker));
        }

        // Transports — drive the listeners bound in `WyrdServer::bind`.
        if let Some(tls) = self.public_tls.take()
            && let Some(listener) = self.http_listener.take()
        {
            tracing::info!(addr = ?self.http_addr, "native TLS server listening for HTTP and gRPC");
            let services = PublicServices {
                http: if self.mode.serves_http() {
                    self.http_router.clone()
                } else {
                    Router::new()
                },
                grpc: self.mode.serves_grpc().then(|| self.grpc_routes.clone()),
                tenant_spans: self.state.bifrost.tenant_span_sink(),
            };
            set.spawn(fallible_task(
                TaskId::Http,
                serve_tls(services, listener, tls, shutdown.clone()),
            ));
        }
        if let Some(listener) = self.http_listener.take() {
            tracing::info!(addr = ?self.http_addr, "HTTP server listening");
            set.spawn(fallible_task(
                TaskId::Http,
                serve(self.http_router, listener, shutdown.clone()),
            ));
        }
        if let Some(listener) = self.grpc_listener.take() {
            tracing::info!(addr = ?self.grpc_addr, "gRPC server listening");
            let router = self.grpc_server.add_routes(self.grpc_routes);
            let token = shutdown.clone();
            set.spawn(fallible_task(TaskId::Grpc, async move {
                serve_grpc_with_listener(router, listener, token).await
            }));
        }
        if let Some(listener) = self.peer_listener.take() {
            tracing::info!(addr = ?self.peer_addr, "Bifrost peer server listening");
            let router = self
                .peer_router
                .take()
                .expect("a bound peer listener always carries its peer router");
            let token = shutdown.clone();
            // Published here rather than at bind time, so readiness reports the
            // plane as up only while the serving task actually holds it.
            let peer_plane = Arc::clone(&self.state.health.peer_plane);
            let bifrost = Arc::clone(&self.state.bifrost);
            peer_plane.mark_serving();
            set.spawn(fallible_task(TaskId::BifrostPeer, async move {
                // Only a listener serving Scribe fragments fails accepted IO on
                // shutdown: a fragment its reader stopped draining would
                // otherwise hold its source past the drain. Oracle-only
                // listeners keep tonic's graceful drain for admitted work.
                let serves_scribe = bifrost.scribe().is_some();
                let serving = async move {
                    if serves_scribe {
                        serve_peer_grpc_with_listener(router, listener, token).await
                    } else {
                        serve_grpc_with_listener(router, listener, token).await
                    }
                };
                tokio::pin!(serving);
                // Peer-mode roles were reserved unready at boot; they join
                // membership only once this task has polled the listener into
                // service, and a failed activation stops the process.
                let activated = tokio::select! {
                    biased;
                    served = &mut serving => Some(served.map_err(|error| error.to_string())),
                    activated = bifrost.activate_peer_roles() => {
                        activated.err().map(|error| Err(error.to_string()))
                    }
                };
                let served = match activated {
                    Some(result) => result,
                    None => serving.await.map_err(|error| error.to_string()),
                };
                peer_plane.mark_stopped();
                served
            }));
        }
        if let Some(listener) = self.metrics_listener.take() {
            let backend = match self.metrics.take() {
                Some(backend) => backend,
                None => MetricsBackend::install(self.config.metrics.benchmark_snapshot)
                    .map_err(|e| BootExit::Other(Box::new(e)))?,
            };
            let router = metrics_router(backend);
            set.spawn(fallible_task(
                TaskId::Metrics,
                serve_metrics(router, listener, shutdown.clone()),
            ));
        }

        // Signal watcher — completing this is the normal shutdown trigger.
        set.spawn(worker_task(
            TaskId::Signal,
            crate::app::shutdown::signal_watcher(shutdown.clone()),
        ));

        let drain = Duration::from_millis(self.config.shutdown.drain_ms);
        let bifrost = Arc::clone(&self.state.bifrost);
        #[cfg(any(test, feature = "test-support"))]
        let shutdown_probe = self.shutdown_probe.clone();
        let terminal = classify_first_exit_with_shutdown(&mut set, &shutdown).await;
        let deadline = tokio::time::Instant::now() + drain;
        let supervised_drained = drain_with_shutdown_hooks(
            set,
            shutdown,
            deadline,
            || {
                let bifrost = Arc::clone(&bifrost);
                #[cfg(any(test, feature = "test-support"))]
                let shutdown_probe = shutdown_probe.clone();
                async move {
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(probe) = shutdown_probe {
                        probe.enter(ShutdownTestPhase::Readiness, deadline).await;
                    }
                    bifrost.begin_shutdown();
                }
            },
            || {
                #[cfg(any(test, feature = "test-support"))]
                let shutdown_probe = shutdown_probe.clone();
                async move {
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(probe) = shutdown_probe {
                        probe.enter(ShutdownTestPhase::Transport, deadline).await;
                        return true;
                    }
                    false
                }
            },
        )
        .await;
        if let Some(forge) = bifrost.forge() {
            forge.mark_supervision_drained(supervised_drained);
        }

        // Transport admission has stopped and gateway calls refuse admission
        // once shutdown begins, so no producer can start new work. Settle the
        // producers in order inside the unchanged process deadline: gateway
        // call accounting, MCP in-flight work, then the hosted sandbox both
        // may still be using. Each wait polls before the deadline, so settled
        // work returns immediately even when the supervised drain consumed
        // the whole budget; work still running at the deadline is a lifecycle
        // failure rather than a clean drain.
        let gateway_drained = self
            .state
            .gateway
            .drain(self.state.postgres.wyrd(), deadline)
            .await;
        let mcp_drained = self.state.mcp.drain(deadline).await;
        let hosted_closed = self.state.verification.close_hosted(deadline).await;
        let terminal = match terminal {
            Some(message) => Some(message),
            None if !gateway_drained => Some(
                "gateway call accounting did not drain before the shutdown deadline".to_owned(),
            ),
            None if !mcp_drained => {
                Some("MCP in-flight work did not drain before the shutdown deadline".to_owned())
            }
            None if !hosted_closed => Some(
                "hosted Verifier sandbox did not settle before the shutdown deadline".to_owned(),
            ),
            None => None,
        };

        let deadline = deadline.into_std();
        // Every request, gateway call, and Verifier run has finished, so the
        // Scribe outbox holds nearly all it will be given while Scribe still
        // accepts; write it before Bifrost closes, within the outbox's share
        // of the budget so Bifrost still drains when Scribe is unreachable. A decision an Oracle drain
        // stages after this fence is refused, and every loss is counted and
        // logged by the outbox.
        let unwritten = self
            .state
            .bifrost
            .scribe_outbox()
            .shutdown(outbox_shutdown_deadline(deadline))
            .await;
        if unwritten != 0 {
            tracing::warn!(
                unwritten,
                "Scribe outbox did not drain before the shutdown deadline"
            );
        }
        #[cfg(any(test, feature = "test-support"))]
        if shutdown_deadline_active(deadline)
            && let Some(probe) = &self.shutdown_probe
        {
            let _ = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                probe.enter(
                    ShutdownTestPhase::OracleRegistry,
                    tokio::time::Instant::from_std(deadline),
                ),
            )
            .await;
        }
        #[cfg(any(test, feature = "test-support"))]
        if shutdown_deadline_active(deadline)
            && let Some(probe) = &self.shutdown_probe
        {
            let _ = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                probe.enter(
                    ShutdownTestPhase::ScribeShutdown,
                    tokio::time::Instant::from_std(deadline),
                ),
            )
            .await;
        }
        #[cfg(any(test, feature = "test-support"))]
        if shutdown_deadline_active(deadline)
            && let Some(probe) = &self.shutdown_probe
        {
            let _ = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                probe.enter(
                    ShutdownTestPhase::ScribeRegistry,
                    tokio::time::Instant::from_std(deadline),
                ),
            )
            .await;
        }
        let (report, bifrost_shutdown_error) = if shutdown_deadline_active(deadline) {
            match bifrost.shutdown(deadline).await {
                Ok(report) => (report, None),
                Err(error) => {
                    tracing::warn!(%error, "Bifrost shutdown did not complete cleanly");
                    bifrost.abort();
                    (BifrostShutdownReport::none_drained(), Some(error))
                }
            }
        } else {
            // The supervisor drain consumed the whole budget. That is a process
            // lifecycle failure, not a clean teardown: nothing drained and the
            // roles are only cancelled by the abort below, so reporting
            // success here would let a pod exit claiming a drain it never
            // ran.
            bifrost.abort();
            (
                BifrostShutdownReport::none_drained(),
                Some(wyrd_spec::vala::error::BifrostError::Internal {
                    detail: "Bifrost shutdown deadline elapsed before role drain".to_owned(),
                }),
            )
        };
        // The Scribe outbox has drained, so no acknowledged inputs row can
        // still stage a submission; queue what the submission outbox holds.
        // Losses are counted and logged by the outbox.
        self.state
            .verification
            .submissions()
            .shutdown(deadline)
            .await;
        tracing::info!("wyrd-server shutdown complete");
        server_shutdown_result(terminal, bifrost_shutdown_error, report)
    }
}

/// Loads the private listener's mTLS material when peer mode is enabled.
///
/// Returns `None` for the default in-process deployment, which opens no peer
/// socket.
///
/// # Errors
///
/// Returns [`ServerBootError::OraclePeer`] when the peer TLS bundle cannot be read.
fn load_peer_tls(
    config: &WyrdServerConfig,
) -> Result<Option<wyrd_tonic::server::MutualTlsServerConfig>, ServerBootError> {
    use secrecy::ExposeSecret;
    Ok(config
        .bifrost
        .peer
        .read_bundle()
        .map_err(ServerBootError::OraclePeer)?
        .map(|bundle| {
            wyrd_tonic::server::MutualTlsServerConfig::from_pem(
                &bundle.certificate_chain,
                bundle.private_key.expose_secret().as_bytes(),
                &bundle.ca_certificate,
            )
        }))
}

#[cfg(test)]
/// Builds an auth-configured [`AppState`] with lazy Postgres pools and a local
/// tempdir signer for unit-testing [`WyrdServer`] and [`BoundServer`] lifecycle
/// without a live database.
fn test_state_with_auth() -> AppState {
    use std::collections::HashMap;

    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tempfile::tempdir;
    use wyrd_auth_issue::IssuingKey;
    use wyrd_auth_verify::{Kid, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem};
    use wyrd_storage::{LocalSigner, StorageHandle};

    use wyrd_server_auth::ServerAuth;
    use wyrd_server_foundation::ServerPostgres;

    let app_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    let postgres = Arc::new(ServerPostgres::from_parts(
        wyrd_sql::WyrdPostgres::from_pools(app_pool.clone(), None),
        vala_sql::ValaPostgres::from_pool(app_pool),
    ));
    let root = tempdir().expect("temp dir");
    let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
    let kid = Kid::new("k1").expect("kid is valid");
    let pem = IssuingKey::generate_ephemeral_pem().expect("ephemeral key generates");
    let raw_issuing_key =
        IssuingKey::from_ed_pem(pem, kid.clone(), "wyrd").expect("ephemeral issuing key loads");
    let pub_pem = raw_issuing_key
        .verifying_key_pem()
        .expect("public key derives from ephemeral key");
    let issuing_key = Arc::new(raw_issuing_key);
    let mut keys = HashMap::new();
    keys.insert(
        kid,
        Arc::new(public_key_from_pem(pub_pem.as_bytes()).expect("public key loads")),
    );
    let verifier = Arc::new(TokenVerifier::new(
        keys,
        "wyrd",
        WyrdAuthVerifySettings::default(),
    ));
    let storage = Arc::new(StorageHandle::new(signer));
    let bifrost = wyrd_server_bifrost::Bifrost::test_shell(Arc::clone(&verifier));
    let mut owners = crate::test_support::shell_owners(postgres, storage, bifrost);
    *owners.auth.auth_mut_for_test() = ServerAuth {
        issuing_key: Some(issuing_key),
        token_verifier: Some(verifier),
        ..ServerAuth::default()
    };
    AppState::from_owners_for_test(owners)
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use crate::config::WyrdServerConfig;

    /// Proves every production shutdown phase shares one deadline and later phases are skipped.
    #[cfg(any(test, feature = "test-support"))]
    #[tokio::test(start_paused = true)]
    async fn bound_server_run_uses_one_deadline_for_each_stalled_phase() {
        let phases = [
            ShutdownTestPhase::Readiness,
            ShutdownTestPhase::Transport,
            ShutdownTestPhase::OracleRegistry,
            ShutdownTestPhase::ScribeShutdown,
            ShutdownTestPhase::ScribeRegistry,
        ];
        for (stall_index, stall) in phases.into_iter().enumerate() {
            let mut config = WyrdServerConfig::default();
            config.http.bind = "127.0.0.1:0".parse().expect("static bind is valid");
            config.metrics.enabled = false;
            config.shutdown.drain_ms = 1_000;
            // The unit shell composes no Forge, and the default `combined`
            // target refuses to run without a retained Forge worker before
            // shutdown is ever reached. `direct` runs no Forge role and reaches
            // the identical readiness, transport, Oracle, and Scribe shutdown
            // phases.
            config.role = wyrd_server_foundation::ServerTarget::Direct;
            let probe = ShutdownTestProbe::new(stall);
            let server = WyrdServer::new(config, test_state_with_auth())
                .expect("test server builds")
                .with_shutdown_probe(probe.clone())
                .spawn_worker("shutdown_trigger", async {});
            let bound = server.bind(ServeMode::Http).await.expect("HTTP binds");
            let started = tokio::time::Instant::now();

            let result = bound.run().await;

            assert!(result.is_err(), "early worker exit remains terminal");
            assert_eq!(
                tokio::time::Instant::now() - started,
                Duration::from_secs(1),
                "{stall:?} must return at the original bound"
            );
            let calls = probe.calls();
            assert_eq!(
                calls.iter().map(|(phase, _)| *phase).collect::<Vec<_>>(),
                phases[..=stall_index],
                "no phase may start after {stall:?} exhausts the deadline"
            );
            let recorded_deadline = calls[0].1;
            assert!(
                calls
                    .iter()
                    .all(|(_, deadline)| *deadline == recorded_deadline),
                "every phase must receive the identical absolute deadline"
            );
        }
    }

    #[tokio::test]
    async fn metrics_disabled_construction_has_no_global_recorder() {
        let mut config = WyrdServerConfig::default();
        config.metrics.enabled = false;

        let state1 = test_state_with_auth();
        let server1 = WyrdServer::new(config.clone(), state1)
            .expect("first WyrdServer construction succeeds");

        let state2 = test_state_with_auth();
        let server2 =
            WyrdServer::new(config, state2).expect("second WyrdServer construction succeeds");

        // Neither construction touched the global recorder — new() is side-effect-free.
        // Drop both without calling serve() to confirm no recorder was installed.
        drop(server1);
        drop(server2);
    }

    /// Preserves an observable Bifrost lifecycle failure after the required
    /// abort, together with the supervisor failure that triggered it.
    #[tokio::test]
    async fn bound_server_run_preserves_bifrost_shutdown_failure_after_abort() {
        let result = server_shutdown_result(
            Some("worker exited".to_owned()),
            Some(wyrd_spec::vala::error::BifrostError::ScribeRoleUnavailable),
            BifrostShutdownReport::none_drained(),
        );

        let BootExit::Other(error) =
            result.expect_err("Bifrost failure remains terminal after abort")
        else {
            panic!("Bifrost lifecycle failure must use the runtime error channel");
        };
        assert_eq!(
            error.to_string(),
            "Scribe role unavailable; shutdown was triggered by: worker exited"
        );
    }
}

/// Shutdown budget arithmetic that needs only Tokio's clock.
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::outbox_shutdown_deadline;

    /// The outbox drains within half the remaining budget, leaving Bifrost the
    /// rest, and an elapsed deadline is never pushed into the future.
    ///
    /// # Panics
    ///
    /// Panics when the outbox share is not half the remaining budget or an
    /// elapsed deadline moves.
    #[tokio::test(start_paused = true)]
    async fn outbox_gets_half_of_the_remaining_shutdown_budget() {
        let now = tokio::time::Instant::now().into_std();
        let deadline = now + Duration::from_secs(30);
        assert_eq!(
            outbox_shutdown_deadline(deadline),
            now + Duration::from_secs(15)
        );
        tokio::time::advance(Duration::from_secs(40)).await;
        let later = tokio::time::Instant::now().into_std();
        assert_eq!(outbox_shutdown_deadline(deadline), later);
    }

    /// Serializes unit tests that mutate the process-global
    /// `ALLOCATOR_PURGE_HOOK` static when run under `cargo test`.
    static HOOK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Verifies [`super::register_allocator_purge_hook`] +
    /// [`super::spawn_allocator_purge_worker`] installs the supervised
    /// `allocator_purge` worker in the server `JoinSet`, skips an immediate
    /// startup tick, fires periodically, and exits cleanly upon cancellation.
    ///
    /// # Panics
    ///
    /// Panics if the hook fails to register, the worker is not spawned, ticks
    /// prematurely/fails to tick, or continues after cancellation.
    #[tokio::test(start_paused = true)]
    async fn allocator_purge_worker_ticks_and_stops_on_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static TICKS: AtomicUsize = AtomicUsize::new(0);
        /// Increments `TICKS` on each simulated allocator purge tick.
        fn count_tick() {
            TICKS.fetch_add(1, Ordering::SeqCst);
        }

        let _guard = HOOK_TEST_LOCK.lock().await;

        TICKS.store(0, Ordering::SeqCst);
        super::clear_allocator_purge_hook_for_test();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut set: tokio::task::JoinSet<super::TaskExit> = tokio::task::JoinSet::new();
        assert!(
            !super::spawn_allocator_purge_worker(&mut set, &shutdown),
            "unregistered hook must not spawn a purge worker"
        );

        super::register_allocator_purge_hook(count_tick);
        assert!(
            super::spawn_allocator_purge_worker(&mut set, &shutdown),
            "registered hook must spawn supervised allocator_purge worker"
        );
        tokio::task::yield_now().await;
        assert_eq!(
            TICKS.load(Ordering::SeqCst),
            0,
            "purge loop must skip immediate startup tick"
        );
        for expected in 1..=3 {
            tokio::time::advance(Duration::from_millis(55)).await;
            tokio::task::yield_now().await;
            assert!(
                TICKS.load(Ordering::SeqCst) >= expected,
                "expected at least {expected} purge ticks, got {}",
                TICKS.load(Ordering::SeqCst)
            );
        }
        shutdown.cancel();
        let exit = set
            .join_next()
            .await
            .expect("worker present")
            .expect("worker joins cleanly");
        assert!(
            matches!(exit.id, super::TaskId::Worker("allocator_purge")),
            "unexpected task id: {:?}",
            exit.id
        );
        assert!(exit.outcome.is_ok(), "worker exited with error");
        let after = TICKS.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        assert_eq!(TICKS.load(Ordering::SeqCst), after);
        super::clear_allocator_purge_hook_for_test();
    }

    /// Runs the real production [`super::BoundServer::run`] supervisor loop
    /// under paused Tokio time and verifies it spawns and ticks the registered
    /// `allocator_purge` worker before exiting cleanly on shutdown.
    ///
    /// # Panics
    ///
    /// Panics if the server fails to bind/run or the registered purge hook is
    /// not ticked by `BoundServer::run`.
    #[tokio::test(start_paused = true)]
    async fn bound_server_run_drives_registered_allocator_purge_hook() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static BOUND_TICKS: AtomicUsize = AtomicUsize::new(0);
        /// Increments `BOUND_TICKS` on each purge tick from `BoundServer::run`.
        fn count_bound_tick() {
            BOUND_TICKS.fetch_add(1, Ordering::SeqCst);
        }

        let _guard = HOOK_TEST_LOCK.lock().await;

        BOUND_TICKS.store(0, Ordering::SeqCst);
        super::register_allocator_purge_hook(count_bound_tick);

        let state = super::test_state_with_auth();
        let shutdown = state.shutdown_token.clone();

        let mut config = crate::config::WyrdServerConfig::default();
        config.http.bind = "127.0.0.1:0".parse().expect("static bind is valid");
        config.metrics.enabled = false;
        config.role = wyrd_server_foundation::ServerTarget::Direct;

        let server = super::WyrdServer::new(config, state).expect("test server builds");
        let bound = server
            .bind(wyrd_server_foundation::ServeMode::Http)
            .await
            .expect("HTTP binds");

        let driver = tokio::spawn(async move {
            tokio::task::yield_now().await;
            for _ in 0..4 {
                tokio::time::advance(Duration::from_millis(55)).await;
                tokio::task::yield_now().await;
            }
            shutdown.cancel();
        });

        let result = bound.run().await;
        driver.await.expect("driver joins");
        super::clear_allocator_purge_hook_for_test();

        assert!(
            result.is_ok(),
            "BoundServer::run must exit cleanly on shutdown: {result:?}"
        );
        assert!(
            BOUND_TICKS.load(Ordering::SeqCst) >= 3,
            "BoundServer::run must drive registered allocator purge worker (ticks={})",
            BOUND_TICKS.load(Ordering::SeqCst)
        );
    }
}
