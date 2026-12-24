//! Server-side Bifrost runtime state: Gate, Scribe, Oracle, Forge, role
//! lifecycles, and dedicated coordination/compaction runtime owners.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
#[cfg(any(test, feature = "test-support"))]
use std::time::Duration;
use std::time::Instant;

use bifrost_oracle::bulk::BulkIngest;
use bifrost_oracle::catalog::BifrostCatalog;
use bifrost_oracle::cluster::{BifrostPeerTls, ClusterRegistry, ClusterTask, RegisteredRole};
use bifrost_oracle::forge::{Forge as ForgeCoordinator, ForgeWorker};
use bifrost_oracle::gate::{Gate, IngressAdmission};
use bifrost_oracle::oracle::follower::{PhysicalPlanFollower, ScribeTailResolver};
use bifrost_oracle::oracle::peer::{PeerSecurityAudit, PeerTicketVerifier};
use bifrost_oracle::oracle::{
    AuthorizedQueryContext, BootPrimingLimits, BootPrimingReport, Oracle as OracleEngine,
    OracleQueryStream,
};
use bifrost_oracle::resources::{BifrostRoleResources, OracleResources, ScribeResources};
use bifrost_oracle::scribe::ScribeImpl;
use bifrost_oracle::scribe::tail_rpc::FetchLiveTailService;
use bifrost_oracle::usage::IngressBudgetObserver;
use tokio::sync::Mutex;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use wyrd_auth_verify::TokenVerifier;
use wyrd_server_foundation::{DeploymentProfile, EngineWorker, ServerPostgres, ServerTarget};
use wyrd_server_outbox::{DiagnosticWriter, ScribeOutbox, ServerSpanSink};
use wyrd_spec::vala::api::BifrostQueryRequest;

use crate::config::{BifrostRuntimeConfig, ForgeRuntimeConfig};
use crate::data_root::BifrostDataRoot;
use crate::error::BifrostBootError;
#[cfg(any(test, feature = "test-support"))]
use crate::oracle::SilentForwardPeer;

/// External dependency graph consumed exactly once by production Bifrost composition.
pub struct BifrostBuildInputs {
    /// Closed process target controlling the selected subsystem graph.
    pub target: ServerTarget,
    /// Deployment posture used for fail-closed peer transport validation.
    pub deployment_profile: DeploymentProfile,
    /// Shared production PostgreSQL handles.
    pub postgres: ServerPostgres,
    /// This node's one Bifrost storage owner.
    ///
    /// Retained so every co-located role shares one pointer-identical object
    /// store and one request ceiling, rather than each role composing its own
    /// view of the same backend.
    pub bifrost_storage: Arc<bifrost_oracle::storage::BifrostStorage>,
    /// Shared tenant-qualified Bifrost catalog.
    pub catalog: Arc<BifrostCatalog>,
    /// One root-derived resource graph for every selected local role.
    pub resources: BifrostRoleResources,
    /// One shared current-ready cluster registry.
    pub cluster: Arc<ClusterRegistry>,
    /// Exact public and private request token verifier.
    pub token_verifier: Arc<TokenVerifier>,
    /// Cluster mTLS identity loaded from `WYRD_PEER_TLS_DIR`.
    ///
    /// `Some` exactly in explicit peer mode. A process-local node has no
    /// peers, so every outbound peer transport is absent rather than plaintext.
    pub peer_tls: Option<BifrostPeerTls>,
    /// Immutable role configuration snapshot.
    pub config: BifrostRuntimeConfig,
    /// Immutable Forge configuration snapshot.
    pub forge_config: ForgeRuntimeConfig,
    /// Stable physical node identity.
    pub node_id: wyrd_spec::vala::api::NodeId,
    /// Private endpoint advertised by selected fenced roles.
    pub advertise_addr: String,
    /// Exclusively owned local root from which every role path is derived.
    pub data_root: BifrostDataRoot,
    /// Process shutdown signal injected into every selected owner.
    pub shutdown: CancellationToken,
    /// Budget admission handle Gate asks before accepting each public write.
    pub ingress_admission: IngressAdmission,
    /// Budget observer Scribe notifies as ingress writes are accepted.
    pub ingress_budget_observer: Arc<dyn IngressBudgetObserver>,
}

/// Composed inputs for one selected Oracle query role.
///
/// `compose_bifrost` derives every field from the process-wide resource graph
/// before the role exists, so they travel together as one value rather than as
/// a long positional argument list whose order carries no meaning.
pub struct OracleBuildInputs {
    /// Distributed query engine this role wraps with lifecycle ownership.
    pub engine: Arc<OracleEngine>,
    /// Shared tenant-qualified Bifrost catalog.
    pub catalog: Arc<BifrostCatalog>,
    /// Cluster registration this role heartbeats against.
    pub registered_role: RegisteredRole,
    /// Shared current-ready cluster registry.
    pub cluster: Arc<ClusterRegistry>,
    /// Transport carrying lifecycle control to peer participants.
    pub lifecycle_transport: Arc<crate::oracle::OracleLifecycleTransport>,
    /// Root-derived resource capability for the Oracle role.
    pub resources: OracleResources,
    /// Peer runtime owning outbound fragment dispatch.
    pub peer: Arc<crate::oracle::OraclePeerRuntime>,
    /// Process drain signal, cancelled when the supervised drain begins.
    pub process_drain: CancellationToken,
}

/// Composed inputs for one selected Scribe ingest role.
///
/// Mirrors [`OracleBuildInputs`]: the composer resolves each dependency from
/// the shared resource graph, then hands the role one cohesive value.
pub struct ScribeBuildInputs {
    /// Embedded Scribe implementation this role wraps.
    pub ingest: Arc<ScribeImpl>,
    /// Shared tenant-qualified Bifrost catalog.
    pub catalog: Arc<BifrostCatalog>,
    /// Root-derived resource capability for the Scribe role.
    pub resources: ScribeResources,
    /// Shared current-ready cluster registry.
    pub cluster: Arc<ClusterRegistry>,
    /// Cluster registration this role heartbeats against.
    pub registered_role: RegisteredRole,
    /// Verifier admitting inbound peer fragment tickets.
    pub fragment_verifier: Arc<dyn PeerTicketVerifier>,
    /// Audit sink for refused inbound fragment requests.
    pub fragment_security_audit: Arc<dyn PeerSecurityAudit>,
    /// Process drain signal, cancelled when the supervised drain begins.
    pub process_drain: CancellationToken,
    /// Whether boot already activated the fence; `false` keeps heartbeats
    /// unready until [`Scribe::activate`] runs once the peer listener serves.
    pub activated: bool,
}

/// Sole owner of the dedicated Tokio runtime that hosts Scribe coordination tasks.
///
/// The coordination runtime executes the sixteen `ShardOwner::run` lanes plus
/// the Scribe reconciliation and persistence loops. Every consumer of that
/// executor holds a [`tokio::runtime::Handle`], never the [`Runtime`] value, so
/// this owner is the only place in the process where the runtime itself is
/// reachable. It is deliberately **not** `Clone` and is never stored on
/// [`AppState`], [`Bifrost`], [`Scribe`], or [`Oracle`]: a runtime reachable
/// from a per-request-cloned graph would be dropped on whichever clone happened
/// to die last, and [`Runtime::drop`] blocks to join its workers, which panics
/// when it runs on an async frame.
///
/// [`Runtime`]: tokio::runtime::Runtime
/// [`Runtime::drop`]: tokio::runtime::Runtime
pub struct ScribeCoordinationRuntime {
    /// The dedicated executor, present only when this process selected Scribe.
    runtime: Option<tokio::runtime::Runtime>,
}

impl ScribeCoordinationRuntime {
    /// Takes sole ownership of a composed coordination runtime.
    ///
    /// `runtime` is `None` for every process that did not select the Scribe
    /// role; those targets never build a dedicated executor and their owner is
    /// an inert value whose drop does nothing.
    pub const fn new(runtime: Option<tokio::runtime::Runtime>) -> Self {
        Self { runtime }
    }
}

impl Drop for ScribeCoordinationRuntime {
    /// Releases the coordination runtime without blocking the dropping thread.
    ///
    /// [`tokio::runtime::Runtime::shutdown_background`] detaches the worker
    /// threads instead of joining them, so it is legal from any context —
    /// including the async frame that `async fn main` forces on the final drop
    /// of the composed server. Because it does not wait, drop ordering is
    /// load-bearing: this owner must outlive Scribe role drain, otherwise a
    /// shard owner still holding WAL segments or post-`COMMIT` memtable state is
    /// abandoned mid-flight. Both production (`app::run` drops it after
    /// `BoundServer::run` returns) and the test harness (which drops it after
    /// the serve task joins) satisfy that ordering.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Sole owner of the dedicated Tokio runtime that hosts Forge compaction runners.
///
/// Only admitted compaction plan runners execute here. Everything else the
/// Forge worker does — durable claims, maintenance strategies, reconciliation,
/// settlement — stays on the ambient server runtime, so a saturated rewrite
/// cannot starve the loop that would otherwise settle it.
///
/// Ownership follows [`ScribeCoordinationRuntime`] exactly and for the same
/// reason: consumers hold a [`tokio::runtime::Handle`], this owner holds the
/// only [`Runtime`], it is deliberately **not** `Clone`, and it is never stored
/// on a per-request-cloned graph whose last surviving clone would run blocking
/// [`Runtime::drop`] glue on an async frame.
///
/// [`Runtime`]: tokio::runtime::Runtime
/// [`Runtime::drop`]: tokio::runtime::Runtime
pub struct ForgeCompactionRuntime {
    /// The dedicated executor, present only when this process selected the
    /// Forge worker role.
    runtime: Option<tokio::runtime::Runtime>,
}

impl ForgeCompactionRuntime {
    /// Takes sole ownership of a composed compaction runtime.
    ///
    /// `runtime` is `None` for every process that did not select the Forge
    /// worker role; those targets never build a dedicated executor and their
    /// owner is an inert value whose drop does nothing.
    pub const fn new(runtime: Option<tokio::runtime::Runtime>) -> Self {
        Self { runtime }
    }

    /// Returns the handle admitted compaction runners are spawned on.
    ///
    /// `None` for a process without the Forge worker role, which never spawns a
    /// runner in the first place. The handle is cloned out of the owner rather
    /// than out of the raw runtime so that composition cannot hand a worker an
    /// executor this owner does not hold, and therefore does not release.
    pub fn handle(&self) -> Option<tokio::runtime::Handle> {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.handle().clone())
    }
}

impl Drop for ForgeCompactionRuntime {
    /// Releases the compaction runtime without blocking the dropping thread.
    ///
    /// [`tokio::runtime::Runtime::shutdown_background`] detaches the worker
    /// threads rather than joining them, so it is legal from the async frame
    /// that `async fn main` forces on the final drop of the composed server.
    /// Because it does not wait, drop ordering is load-bearing: this owner must
    /// outlive Forge worker supervision, otherwise a runner that has already
    /// written output objects and is about to Prepare its operation is
    /// abandoned mid-flight and leaves durable ambiguity behind. Both
    /// production (`app::run` drops it after the supervised worker returns) and
    /// the test harness satisfy that ordering.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// One composed Bifrost graph paired with the coordination runtime that hosts it.
///
/// `compose_bifrost` produces two values with different ownership rules: the
/// shareable [`Bifrost`] graph, and the single non-`Clone`
/// [`ScribeCoordinationRuntime`] owner. They travel together as one named value
/// so callers cannot silently drop the owner and leave the shard lanes running
/// on a runtime nothing holds.
pub struct ComposedBifrost {
    /// Shareable composition root published into [`AppState`].
    pub bifrost: Arc<Bifrost>,
    /// Sole owner of the executor backing the composed Scribe role.
    pub coordination_runtime: ScribeCoordinationRuntime,
    /// Sole owner of the executor backing admitted Forge compaction runners.
    pub compaction_runtime: ForgeCompactionRuntime,
    /// Exclusive local data-root owner the caller retains while the graph runs.
    pub data_root: BifrostDataRoot,
}

/// Existing concrete production controls injected by server journeys.
///
/// The shared composer consumes these values while building the same owners as
/// production. The completed [`Bifrost`] never retains this test-only DTO.
#[cfg(any(test, feature = "test-support"))]
pub struct BifrostTestControls {
    /// Deterministic Forge wall clock.
    pub forge_clock: bifrost_oracle::forge::ForgeClock,
    /// Explicit wake/observation handle for the production Forge scheduler.
    pub forge_scheduler_trigger: bifrost_oracle::forge::ForgeSchedulerTrigger,
    /// Optional observer of completed Forge worker tasks.
    pub forge_completion_observer: Option<bifrost_oracle::forge::ForgeWorkerCompletionObserver>,
    /// Optional production Forge configuration override used by focused journeys.
    pub forge_config: Option<bifrost_oracle::forge::ForgeConfig>,
    /// Optional catalog wrapper used to inject catalog uncertainty.
    pub forge_catalog: Option<Arc<dyn iceberg::Catalog>>,
    /// Optional object-store wrapper used to inject object-store behavior.
    pub forge_object_store: Option<Arc<dyn bifrost_oracle::forge::ForgeObjectStore>>,
    /// Deterministic delay in the existing Scribe WAL IO lane.
    pub scribe_wal_sync_delay: Duration,
    /// Optional complete override of the production Scribe geometry.
    ///
    /// Scaled production journeys need the assembled-object target and the
    /// rotation limits moved together; a validated geometry is the one value
    /// that carries both without introducing a second policy.
    pub scribe_geometry: Option<bifrost_oracle::scribe::geometry::ScribeGeometry>,
    /// Existing Scribe persistence fault controls.
    pub scribe_persistence_faults: bifrost_oracle::scribe::persistence::PersistenceFaults,
    /// Optional override of the existing Scribe admission configuration.
    pub scribe_admission: Option<bifrost_oracle::scribe::admission::AdmissionConfig>,
    /// Optional accelerated role cadence already installed on the shared registry.
    pub role_timing: Option<bifrost_oracle::cluster::RoleTiming>,
}
/// The one monomorphic Bifrost Gate specialization served by this process.
///
/// Fixing the audit sink to the process [`ScribeOutbox`] keeps [`Bifrost`] and
/// [`AppState`] non-generic while the Gate itself stays generic over its sink.
pub type ServerGate = Gate<ScribeOutbox>;

/// Ordered local lifecycle states for one independently fenced role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum RoleLifecycleState {
    /// The role may advertise readiness and accept new work.
    Serving = 0,
    /// Durable readiness is being removed while accepted transports drain.
    Draining = 1,
    /// Heartbeats are stopped and the owner is rejecting or cancelling work.
    Stopping = 2,
    /// The retained fence has been unregistered.
    Stopped = 3,
}

/// Lock-free owner for monotonic role shutdown transitions.
#[derive(Debug, Clone)]
pub struct RoleLifecycle {
    /// Current [`RoleLifecycleState`] encoded for request-path reads.
    state: Arc<AtomicU8>,
}

impl RoleLifecycle {
    /// Creates a role lifecycle in its serving state.
    fn serving() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(RoleLifecycleState::Serving as u8)),
        }
    }

    /// Reports whether new work and readiness advertisement remain permitted.
    fn is_serving(&self) -> bool {
        self.state.load(Ordering::Acquire) == RoleLifecycleState::Serving as u8
    }

    /// Starts readiness removal exactly once.
    fn begin_draining(&self) -> bool {
        self.state
            .compare_exchange(
                RoleLifecycleState::Serving as u8,
                RoleLifecycleState::Draining as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Advances the owner to heartbeat-stop and work-rejection.
    fn begin_stopping(&self) {
        self.state
            .fetch_max(RoleLifecycleState::Stopping as u8, Ordering::AcqRel);
    }

    /// Records that the exact role fence has completed teardown.
    fn finish(&self) {
        self.state
            .store(RoleLifecycleState::Stopped as u8, Ordering::Release);
    }
}

/// Owns one completely wired Bifrost ingest subsystem for a server process.
///
/// The runtime retains the exact Scribe allocation provided to Gate, its
/// coordination runtime, and the resulting Gate. Keeping the three values
/// together prevents a request path, a test seam, and shutdown from selecting
/// different writers.
#[derive(Clone)]
pub struct Scribe {
    /// Durable Scribe implementation used by every Gate dispatch and lifecycle path.
    ingest: Arc<ScribeImpl>,
    /// Exact role-local source used by private tail reads.
    tail_service: Arc<FetchLiveTailService>,
    /// Request-local governed physical-plan follower for live Scribe assignments.
    fragment_follower: Arc<PhysicalPlanFollower<ScribeTailResolver>>,
    /// Completed request-local Scribe fragment executions.
    fragment_executions: Arc<AtomicU64>,
    /// Footer frames emitted by the Scribe follower owner.
    fragment_footers: Arc<AtomicU64>,
    /// Rows every emitted footer reported, so a journey can bound what its
    /// fragments returned.
    #[cfg(any(test, feature = "test-support"))]
    fragment_footer_rows: Arc<AtomicU64>,
    /// Encoded physical plan of the latest fragment this Scribe executed, so a
    /// journey can inspect the predicate a leader shipped.
    #[cfg(any(test, feature = "test-support"))]
    last_fragment_plan: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Root-derived Scribe resource capability.
    resources: ScribeResources,
    /// Shared current-ready cluster registry.
    cluster: Arc<ClusterRegistry>,
    /// Exact Scribe fence registered after recovery completed.
    registered_role: RegisteredRole,
    /// Monotonic registered-role lifecycle.
    lifecycle: RoleLifecycle,
    /// Shared tenant-qualified catalog retained by the selected data subsystem.
    catalog: Arc<BifrostCatalog>,
    /// Peer-context verifier for Scribe-targeted physical fragments.
    fragment_verifier: Arc<dyn PeerTicketVerifier>,
    /// Durable security audit for rejected Scribe fragment authority.
    fragment_security_audit: Arc<dyn PeerSecurityAudit>,
    /// Process drain signal; cancelled when the supervised drain begins.
    process_drain: CancellationToken,
    /// This role's fenced heartbeat, stopped only at final role shutdown or
    /// abort so the role stays fenced, though unready, while the process drains.
    heartbeat: Arc<ClusterTask>,
    /// Readiness value preserved by heartbeats during transport drain.
    advertise_ready: Arc<AtomicBool>,
    /// Withdraws this role when its WAL faults; ends with `process_drain`.
    wal_fault_monitor: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Synchronously aborts the WAL fault monitor.
    wal_fault_monitor_abort: AbortHandle,
}

mod oracle_lifecycle;
pub use oracle_lifecycle::Oracle;

/// Withdraws this Scribe role once its WAL faults.
///
/// A WAL integrity or ambiguous-mutation fault is role-local: the writer has
/// already refused new appends, so the monitor closes local readiness, stops
/// the heartbeat advertising it, and marks the exact durable fence unready so
/// no peer routes ingest or live-tail reads here. Accepted work keeps draining
/// through the running shard and persistence owners, WAL and staged files are
/// kept, and the process supervisor is never asked to exit. Only a restart,
/// whose replay finishes before Scribe reports ready, restores the role.
struct ScribeWalFaultMonitor {
    /// Cancelled by the WAL writer when it faults.
    fault: CancellationToken,
    /// Durable cluster registry holding this Scribe's fence.
    cluster: Arc<ClusterRegistry>,
    /// Exact fence registration withdrawn on fault.
    registered_role: RegisteredRole,
    /// Local Scribe lifecycle moved to draining on fault.
    lifecycle: RoleLifecycle,
    /// Readiness flag the heartbeat advertises; cleared on fault.
    advertise_ready: Arc<AtomicBool>,
    /// Role shutdown; ends the monitor without withdrawing anything.
    shutdown: CancellationToken,
}

impl ScribeWalFaultMonitor {
    /// Waits for the WAL fault or role shutdown, and on a fault withdraws
    /// local readiness, the heartbeat advertisement, and the durable fence.
    ///
    /// A failed fence withdrawal is logged; local readiness is already closed.
    async fn run(self) {
        tokio::select! {
            () = self.shutdown.cancelled() => return,
            () = self.fault.cancelled() => {}
        }
        self.advertise_ready.store(false, Ordering::Release);
        self.lifecycle.begin_draining();
        metrics::gauge!("bifrost_role_ready", "role" => "scribe").set(0.0);
        tracing::error!("Scribe WAL faulted; withdrawing Scribe readiness and its cluster fence");
        if let Err(error) = self.cluster.deactivate(&self.registered_role).await {
            tracing::error!(%error, "failed to withdraw the Scribe fence after a WAL fault");
        }
    }
}

impl Scribe {
    /// Borrows the durable Scribe implementation handed to the one Gate.
    ///
    /// Boot needs the exact allocation so the Gate and the lifecycle owner
    /// never select different writers; the field itself stays private so no
    /// request path can reach around the runtime that owns its lifecycle.
    #[must_use]
    pub(crate) const fn ingest(&self) -> &Arc<ScribeImpl> {
        &self.ingest
    }

    /// Returns this Scribe pod's node UUID.
    #[must_use]
    pub fn node_id(&self) -> uuid::Uuid {
        self.ingest.node_id_uuid()
    }

    /// Borrows the underlying [`ScribeImpl`] for background watermark reads.
    #[must_use]
    pub const fn scribe_impl(&self) -> &Arc<ScribeImpl> {
        &self.ingest
    }

    /// Reports whether the injected process shutdown token reached Scribe lifecycle work.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn process_shutdown_observed_for_test(&self) -> bool {
        self.process_drain.is_cancelled()
    }

    /// Explicitly aborts all retained Scribe role work without awaiting.
    ///
    /// This deadline-expiry path signals role cancellation, aborts the
    /// heartbeat and the WAL fault monitor, and aborts retained Scribe
    /// workers. It performs no flush or external await.
    pub(crate) fn abort_shutdown(&self) {
        self.lifecycle.begin_stopping();
        self.process_drain.cancel();
        self.heartbeat.abort();
        self.wal_fault_monitor_abort.abort();
        self.ingest.abort_shutdown();
    }
    /// Builds the Scribe runtime retained by the process composition owner.
    ///
    /// The projection shares Scribe's bounded ingress CPU lane, while an
    /// optional runtime keeps server-created coordination consumers alive.
    ///
    /// # Panics
    ///
    /// Panics if the constructed Scribe has no valid stream identity.
    #[must_use]
    pub fn new(inputs: ScribeBuildInputs) -> Self {
        let ScribeBuildInputs {
            ingest,
            catalog,
            resources,
            cluster,
            registered_role,
            fragment_verifier,
            fragment_security_audit,
            process_drain,
            activated,
        } = inputs;
        let tail_service = Arc::new(
            ingest
                .tail_service()
                .expect("constructed Scribe must retain a valid UUID stream identity"),
        );
        let fragment_follower = Arc::new(PhysicalPlanFollower::new(
            ScribeTailResolver::new(
                Arc::clone(&tail_service),
                Arc::clone(&catalog),
                resources.oracle_partitioning(),
            )
            .with_decode_depot(resources.decode_depot()),
        ));
        // A WAL that faulted during boot replay never advertises ready.
        let advertise_ready = Arc::new(AtomicBool::new(
            activated && !ingest.wal_fault().is_cancelled(),
        ));
        let heartbeat = Arc::new(
            Arc::clone(&cluster)
                .start_readiness_heartbeat(registered_role.clone(), Arc::clone(&advertise_ready)),
        );
        let lifecycle = RoleLifecycle::serving();
        let wal_fault_monitor = tokio::spawn(
            ScribeWalFaultMonitor {
                fault: ingest.wal_fault(),
                cluster: Arc::clone(&cluster),
                registered_role: registered_role.clone(),
                lifecycle: lifecycle.clone(),
                advertise_ready: Arc::clone(&advertise_ready),
                shutdown: process_drain.clone(),
            }
            .run(),
        );
        let wal_fault_monitor_abort = wal_fault_monitor.abort_handle();
        Self {
            ingest,
            tail_service,
            fragment_follower,
            fragment_executions: Arc::new(AtomicU64::new(0)),
            fragment_footers: Arc::new(AtomicU64::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            fragment_footer_rows: Arc::new(AtomicU64::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            last_fragment_plan: Arc::default(),
            resources,
            cluster,
            registered_role,
            lifecycle,
            catalog,
            fragment_verifier,
            fragment_security_audit,
            process_drain,
            heartbeat,
            advertise_ready,
            wal_fault_monitor: Arc::new(Mutex::new(Some(wal_fault_monitor))),
            wal_fault_monitor_abort,
        }
    }

    /// Borrows the exact Scribe role fence retained by this runtime.
    #[must_use]
    pub const fn scribe_registered_role(&self) -> &RegisteredRole {
        &self.registered_role
    }

    /// Borrows the Scribe used by the Gate and lifecycle paths.
    #[must_use]
    pub fn scribe(&self) -> &Arc<ScribeImpl> {
        &self.ingest
    }

    /// Borrows the Bifrost Iceberg catalog owned by this Scribe runtime.
    #[cfg(feature = "bench")]
    #[must_use]
    pub fn catalog(&self) -> &Arc<BifrostCatalog> {
        &self.catalog
    }

    /// Borrows the request-local governed Scribe fragment follower.
    #[must_use]
    pub const fn fragment_follower(&self) -> &Arc<PhysicalPlanFollower<ScribeTailResolver>> {
        &self.fragment_follower
    }

    /// Records one Scribe-owned fragment execution after authenticated
    /// resolution; under `test-support` it also retains `physical_plan_bytes`
    /// as the latest executed fragment plan.
    pub(crate) fn record_fragment_execution(&self, physical_plan_bytes: &[u8]) {
        self.fragment_executions.fetch_add(1, Ordering::AcqRel);
        #[cfg(any(test, feature = "test-support"))]
        if let Ok(mut plan) = self.last_fragment_plan.lock() {
            physical_plan_bytes.clone_into(&mut plan);
        }
        #[cfg(not(any(test, feature = "test-support")))]
        let _ = physical_plan_bytes;
    }

    /// Records one footer emitted by the Scribe-owned fragment stream, which
    /// reported `rows` delivered rows.
    pub(crate) fn record_fragment_footer(&self, rows: u64) {
        self.fragment_footers.fetch_add(1, Ordering::AcqRel);
        #[cfg(any(test, feature = "test-support"))]
        self.fragment_footer_rows.fetch_add(rows, Ordering::AcqRel);
        #[cfg(not(any(test, feature = "test-support")))]
        let _ = rows;
    }

    /// Returns the rows every footer this Scribe emitted reported, summed.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fragment_footer_rows(&self) -> u64 {
        self.fragment_footer_rows.load(Ordering::Acquire)
    }

    /// Returns the encoded physical plan of the latest fragment this Scribe
    /// executed, empty before the first one or after a poisoned record.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn last_fragment_plan(&self) -> Vec<u8> {
        self.last_fragment_plan
            .lock()
            .map(|plan| plan.clone())
            .unwrap_or_default()
    }

    /// Returns exact Scribe follower activity for production-shaped journeys.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fragment_inspection(&self) -> (u64, u64) {
        (
            self.fragment_executions.load(Ordering::Acquire),
            self.fragment_footers.load(Ordering::Acquire),
        )
    }

    /// Borrows the root-derived Scribe resource capability.
    #[must_use]
    pub const fn resources(&self) -> &ScribeResources {
        &self.resources
    }

    /// Returns the shared current-ready cluster registry retained by Scribe.
    #[must_use]
    pub fn cluster(&self) -> Arc<ClusterRegistry> {
        Arc::clone(&self.cluster)
    }

    /// Borrows the context verifier for Scribe fragment dispatch.
    #[must_use]
    pub fn fragment_verifier(&self) -> Arc<dyn PeerTicketVerifier> {
        Arc::clone(&self.fragment_verifier)
    }

    /// Borrows the durable audit sink for Scribe fragment denials.
    #[must_use]
    pub fn fragment_security_audit(&self) -> Arc<dyn PeerSecurityAudit> {
        Arc::clone(&self.fragment_security_audit)
    }

    /// Returns the exact role-local live source served by this Scribe.
    #[must_use]
    pub fn tail_service(&self) -> Arc<FetchLiveTailService> {
        Arc::clone(&self.tail_service)
    }

    /// Reports whether the ingest writer has completed recovery and can accept work.
    ///
    /// Ready also requires this role's own fenced lease in the live membership
    /// snapshot, so a peer-mode Scribe is not ready until its activation
    /// publishes the lease peers dial its tail by.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.lifecycle.is_serving()
            && self.ingest.is_ready()
            && self
                .cluster
                .snapshot()
                .live_scribe_at_fence(
                    self.registered_role.key.node_id,
                    self.registered_role.fencing_token,
                )
                .is_some()
    }

    /// Reports whether this role's WAL faulted and withdrew it until restart.
    #[must_use]
    pub fn wal_faulted(&self) -> bool {
        self.ingest.wal_fault().is_cancelled()
    }

    /// Synchronously closes local Scribe readiness before transport cancellation.
    pub(crate) fn start_draining(&self) {
        if self.lifecycle.begin_draining() {
            metrics::gauge!("bifrost_role_ready", "role" => "scribe").set(0.0);
            self.advertise_ready.store(false, Ordering::Release);
        }
    }

    /// Activates a peer-mode Scribe fence once its private listener serves.
    ///
    /// Boot leaves a peer-mode Scribe reserved but unready so no replica dials
    /// its tail before the socket serves. This advertises readiness to the
    /// heartbeat, marks the exact fence ready, and republishes membership. On
    /// failure it withdraws the advertisement and marks the fence unready. A
    /// Scribe whose WAL faulted, including a failed boot replay, is left
    /// unready and activation succeeds without touching the fence, so the
    /// other peer roles still activate.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostBootError::Scribe`] when the role is no
    /// longer serving or the fence cannot be activated or published.
    pub async fn activate(&self) -> Result<(), BifrostBootError> {
        if self.wal_faulted() {
            return Ok(());
        }
        if !self.lifecycle.is_serving() {
            return Err(BifrostBootError::Scribe(
                "Scribe stopped serving before peer activation".to_owned(),
            ));
        }
        self.advertise_ready.store(true, Ordering::Release);
        let published = match self.cluster.activate(&self.registered_role).await {
            Ok(()) => self.cluster.refresh_snapshot().await,
            Err(error) => Err(error),
        };
        if published.is_err() {
            self.advertise_ready.store(false, Ordering::Release);
            if let Err(error) = self.cluster.deactivate(&self.registered_role).await {
                tracing::warn!(%error, "failed to withdraw Scribe readiness after activation failure");
            }
        }
        published.map_err(|error| BifrostBootError::Scribe(error.to_string()))
    }

    /// Removes Scribe readiness before transport draining begins.
    ///
    /// # Errors
    ///
    /// Returns the registry error when the exact Scribe fence cannot be marked
    /// unready. Local readiness still closes so the process fails closed.
    pub async fn begin_shutdown(&self) -> Result<(), bifrost_oracle::cluster::ClusterError> {
        self.start_draining();
        self.cluster.deactivate(&self.registered_role).await
    }

    /// Stops heartbeat before Scribe drain and unregister.
    ///
    /// # Cancellation
    ///
    /// Cancellation after Gate closes can leave accepted Scribe work for
    /// durable recovery. Cleanup is best-effort and never extends the
    /// caller-owned process deadline.
    pub async fn shutdown(&self, deadline: Instant) {
        let _ = self.shutdown_owner(deadline).await;
        let _ = self.shutdown_registry(deadline).await;
    }

    /// Closes and drains Scribe-owned work and retained role tasks within `deadline`.
    ///
    /// The composite closes Gate first; Scribe may flush work accepted before
    /// that transition while budget remains. Every later join shares `deadline`, and
    /// timed-out retained handles are aborted before this method returns.
    pub(crate) async fn shutdown_owner(
        &self,
        deadline: Instant,
    ) -> Result<(), wyrd_spec::vala::error::BifrostError> {
        self.lifecycle.begin_stopping();
        self.process_drain.cancel();
        if !self.ingest.shutdown(deadline).await {
            return Err(wyrd_spec::vala::error::BifrostError::Internal {
                detail: "Scribe shutdown did not flush every retained owner".to_owned(),
            });
        }
        stop_role_task(&self.heartbeat, deadline, "scribe heartbeat").await?;
        await_role_task(
            &self.wal_fault_monitor,
            deadline,
            "scribe WAL fault monitor",
        )
        .await?;
        Ok(())
    }

    /// Unregisters the exact Scribe fence within `deadline`.
    ///
    /// The exact retained fence is removed only while budget remains. Timeout,
    /// cancellation, or registry failure leaves lifecycle completion unset and
    /// starts no post-deadline retry.
    pub(crate) async fn shutdown_registry(
        &self,
        deadline: Instant,
    ) -> Result<(), wyrd_spec::vala::error::BifrostError> {
        if tokio::time::Instant::now() < tokio::time::Instant::from_std(deadline) {
            match timeout_at(
                tokio::time::Instant::from_std(deadline),
                self.cluster.shutdown_role(self.registered_role.clone()),
            )
            .await
            {
                Ok(Ok(())) => {
                    self.lifecycle.finish();
                    Ok(())
                }
                Ok(Err(_)) | Err(_) => Err(wyrd_spec::vala::error::BifrostError::Internal {
                    detail: "Scribe role registry shutdown failed".to_owned(),
                }),
            }
        } else {
            Err(wyrd_spec::vala::error::BifrostError::Internal {
                detail: "Scribe role registry shutdown exceeded its deadline".to_owned(),
            })
        }
    }
}

/// Stops one owned membership task, waiting until the process shutdown deadline.
///
/// # Errors
///
/// Returns [`BifrostError::Internal`](wyrd_spec::vala::error::BifrostError::Internal)
/// naming `task_name` when the task had to be aborted at `deadline`.
async fn stop_role_task(
    task: &ClusterTask,
    deadline: Instant,
    task_name: &'static str,
) -> Result<(), wyrd_spec::vala::error::BifrostError> {
    if task.stop(tokio::time::Instant::from_std(deadline)).await {
        return Ok(());
    }
    tracing::warn!(task = task_name, "role task exceeded shutdown deadline");
    Err(wyrd_spec::vala::error::BifrostError::Internal {
        detail: format!("{task_name} exceeded shutdown deadline"),
    })
}

/// Wait for one role-owned task until the process shutdown deadline.
async fn await_role_task(
    task: &Mutex<Option<JoinHandle<()>>>,
    deadline: Instant,
    task_name: &'static str,
) -> Result<(), wyrd_spec::vala::error::BifrostError> {
    let Ok(mut guard) = timeout_at(tokio::time::Instant::from_std(deadline), task.lock()).await
    else {
        tracing::warn!(
            task = task_name,
            "role task lock exceeded shutdown deadline"
        );
        return Err(wyrd_spec::vala::error::BifrostError::Internal {
            detail: format!("{task_name} lock exceeded shutdown deadline"),
        });
    };
    let Some(mut task) = guard.take() else {
        return Ok(());
    };
    drop(guard);
    if timeout_at(tokio::time::Instant::from_std(deadline), &mut task)
        .await
        .is_err()
    {
        tracing::warn!(task = task_name, "role task exceeded shutdown deadline");
        task.abort();
        return Err(wyrd_spec::vala::error::BifrostError::Internal {
            detail: format!("{task_name} exceeded shutdown deadline"),
        });
    }
    Ok(())
}

/// One-shot truncation requested by test-tier language journeys.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryStreamFault {
    /// End the next query immediately after its schema frame.
    EofAfterSchema = 1,
    /// End the next query immediately after its first batch frame.
    EofAfterBatch = 2,
    /// Stall the next query after its schema until the HTTP body is cancelled.
    StallAfterSchema = 3,
    /// Bind the next query's resource probe to a waiting observer and change nothing else.
    CaptureProbe = 4,
}

/// Notification-backed one-shot binding of one query's resource probe.
///
/// This is deliberately not a fault. `StallAfterSchema` exists to hold a body
/// open so a cancellation can be observed, and it therefore owns and eventually
/// cancels the stream. A journey that needs the *successful* path's resource
/// evidence cannot use it, so this observes the same probe and leaves the
/// stream entirely to its real caller.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct QueryStreamProbeCapture {
    /// The probe of the query that claimed this capture.
    probe: std::sync::Mutex<Option<Arc<bifrost_oracle::oracle::QueryResourceProbe>>>,
    /// Wakes a waiter once the route has bound the probe.
    bound: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
impl QueryStreamProbeCapture {
    /// Binds the claiming query's probe and wakes any waiter.
    pub fn bind(&self, probe: Arc<bifrost_oracle::oracle::QueryResourceProbe>) {
        if let Ok(mut current) = self.probe.lock() {
            *current = Some(probe);
        }
        self.bound.notify_waiters();
    }

    /// Returns the bound probe, waiting without polling until one arrives.
    ///
    /// The waiter is registered before the current binding is observed, because
    /// [`tokio::sync::Notify::notify_waiters`] wakes only already-registered
    /// waiters; observing first would lose a binding that lands in between and
    /// park this caller forever.
    pub async fn wait_resource_probe(&self) -> Arc<bifrost_oracle::oracle::QueryResourceProbe> {
        loop {
            let notified = self.bound.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(probe) = self.probe.lock().ok().and_then(|probe| probe.clone()) {
                return probe;
            }
            notified.await;
        }
    }
}

/// Notification-backed lifecycle state for one stalled test-tier query body.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct QueryStreamStall {
    /// Records whether the response body reached the deterministic stall.
    entered: AtomicBool,
    /// Wakes a waiter when the response body reaches the deterministic stall.
    entered_notify: tokio::sync::Notify,
    /// Records whether client cancellation dropped the stalled response body.
    dropped: AtomicBool,
    /// Wakes a waiter after stream ownership and response-body state drop.
    dropped_notify: tokio::sync::Notify,
    /// Exact lifecycle observation for the query that claimed this stall.
    resource_probe: std::sync::Mutex<Option<Arc<bifrost_oracle::oracle::QueryResourceProbe>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl QueryStreamStall {
    /// Binds the stall to the existing Oracle query identity before schema emission.
    pub fn bind_resource_probe(&self, probe: Arc<bifrost_oracle::oracle::QueryResourceProbe>) {
        if let Ok(mut current) = self.resource_probe.lock() {
            *current = Some(probe);
        }
    }

    /// Returns the exact lifecycle probe for the query that reached this stall.
    ///
    /// # Errors
    ///
    /// Returns an error when the stall has not been claimed or its lock is poisoned.
    pub fn resource_probe(
        &self,
    ) -> Result<Arc<bifrost_oracle::oracle::QueryResourceProbe>, String> {
        self.resource_probe
            .lock()
            .map_err(|_| "query resource-probe lock poisoned".to_owned())?
            .clone()
            .ok_or_else(|| "query resource probe is not bound".to_owned())
    }

    /// Publishes that the body is blocked immediately after its schema frame.
    pub fn mark_entered(&self) {
        self.entered.store(true, Ordering::Release);
        self.entered_notify.notify_waiters();
    }

    /// Waits without polling until the response reaches its schema stall.
    pub async fn wait_entered(&self) {
        while !self.entered.load(Ordering::Acquire) {
            self.entered_notify.notified().await;
        }
    }

    /// Publishes that cancellation dropped the stalled body and its stream owner.
    pub fn mark_dropped(&self) {
        self.dropped.store(true, Ordering::Release);
        self.dropped_notify.notify_waiters();
    }

    /// Waits without polling until cancellation drops the stalled response body.
    pub async fn wait_dropped(&self) {
        while !self.dropped.load(Ordering::Acquire) {
            self.dropped_notify.notified().await;
        }
    }
}

/// One-shot fault paired with its optional observer/stall handle.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
pub struct ArmedQueryStreamFault {
    /// The armed fault kind.
    pub fault: QueryStreamFault,
    /// Lifecycle handle paired with [`QueryStreamFault::StallAfterSchema`].
    pub stall: Option<Arc<QueryStreamStall>>,
    /// Observer paired with [`QueryStreamFault::CaptureProbe`].
    pub capture: Option<Arc<QueryStreamProbeCapture>>,
}

/// Atomic next-query fault controller each test-enabled [`Bifrost`] owns one of.
///
/// Every reader bound to that runtime claims from the same one-shot slot, so an
/// armed fault reaches whichever query opens next whatever owner runs it.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default, Clone)]
pub struct QueryStreamFaultController {
    /// Armed fault and its paired observer/lifecycle handle under one lock so
    /// concurrent re-arming can never split a fault from its observer.
    armed: Arc<std::sync::Mutex<Option<ArmedQueryStreamFault>>>,
    /// Replaces the configured query-history visibility window, whose
    /// one-day granularity no journey can wait out.
    profile_retention: Arc<std::sync::Mutex<Option<Duration>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl QueryStreamFaultController {
    /// Schedule one truncation and replace any previously scheduled fault.
    pub fn set_next(&self, fault: QueryStreamFault) {
        if let Ok(mut current) = self.armed.lock() {
            *current = Some(ArmedQueryStreamFault {
                fault,
                stall: None,
                capture: None,
            });
        }
    }

    /// Schedules one schema stall and returns its notification-backed lifecycle.
    #[must_use]
    pub fn stall_next_after_schema(&self) -> Arc<QueryStreamStall> {
        let stall = Arc::new(QueryStreamStall::default());
        if let Ok(mut current) = self.armed.lock() {
            *current = Some(ArmedQueryStreamFault {
                fault: QueryStreamFault::StallAfterSchema,
                stall: Some(Arc::clone(&stall)),
                capture: None,
            });
        }
        stall
    }

    /// Arms one passive capture of the next query's resource probe.
    ///
    /// Stored beside the existing next-query fault under one lock, so arming a
    /// capture and scheduling a truncation remain the same one-shot slot: a
    /// journey cannot accidentally observe a query it also truncated.
    #[must_use]
    pub fn capture_next_probe(&self) -> Arc<QueryStreamProbeCapture> {
        let capture = Arc::new(QueryStreamProbeCapture::default());
        if let Ok(mut current) = self.armed.lock() {
            *current = Some(ArmedQueryStreamFault {
                fault: QueryStreamFault::CaptureProbe,
                stall: None,
                capture: Some(Arc::clone(&capture)),
            });
        }
        capture
    }

    /// Bounds query-history visibility to `retention` instead of the
    /// configured whole days.
    pub fn set_profile_retention(&self, retention: Duration) {
        if let Ok(mut current) = self.profile_retention.lock() {
            *current = Some(retention);
        }
    }

    /// The visibility window [`Self::set_profile_retention`] set, if any.
    #[must_use]
    pub fn profile_retention(&self) -> Option<Duration> {
        self.profile_retention
            .lock()
            .ok()
            .and_then(|current| *current)
    }

    /// Claim and clear the one-shot fault and its paired observer atomically.
    #[must_use]
    pub fn claim_with_state(&self) -> Option<ArmedQueryStreamFault> {
        self.armed
            .lock()
            .ok()
            .and_then(|mut current| current.take())
    }

    /// Claim and clear the one-shot fault atomically.
    #[must_use]
    pub fn claim(&self) -> Option<QueryStreamFault> {
        self.claim_with_state().map(|armed| armed.fault)
    }

    /// Takes the observer paired with a claimed probe capture.
    #[must_use]
    pub fn claim_capture(&self) -> Option<Arc<QueryStreamProbeCapture>> {
        self.armed
            .lock()
            .ok()
            .and_then(|mut current| current.as_mut().and_then(|a| a.capture.take()))
    }

    /// Takes the lifecycle state paired with a claimed schema stall.
    #[must_use]
    pub fn claim_stall(&self) -> Option<Arc<QueryStreamStall>> {
        self.armed
            .lock()
            .ok()
            .and_then(|mut current| current.as_mut().and_then(|a| a.stall.take()))
    }

    /// Apply the armed one-shot fault to an in-process consumer's `stream`.
    ///
    /// An end-of-stream fault truncates the frames after the schema or the
    /// first batch, so the consumer meets the same early EOF a broken owner
    /// stream produces. A schema hold is bound to this stream's resource
    /// probe and returned for a consumer that waits on it. A probe capture
    /// is consumed and changes nothing.
    pub fn apply(&self, stream: &mut OracleQueryStream) -> Option<Arc<QueryStreamStall>> {
        let armed = self.claim_with_state()?;
        let kept = match armed.fault {
            QueryStreamFault::EofAfterSchema => 1,
            QueryStreamFault::EofAfterBatch => 2,
            QueryStreamFault::StallAfterSchema => {
                let stall = armed.stall?;
                stall.bind_resource_probe(stream.resource_probe_for_test());
                return Some(stall);
            }
            QueryStreamFault::CaptureProbe => return None,
        };
        let frames = std::mem::replace(&mut stream.frames, Box::pin(futures_util::stream::empty()));
        stream.frames = Box::pin(futures_util::StreamExt::take(frames, kept));
        None
    }
}

/// Bifrost-owned Forge coordinator and worker composition.
#[derive(Clone)]
pub struct Forge {
    /// Selected durable maintenance coordinator.
    coordinator: Option<Arc<ForgeCoordinator>>,
    /// Selected bounded task worker.
    worker: Option<Arc<ForgeWorker>>,
    /// Process lifecycle signal shared by both selected capabilities.
    shutdown: CancellationToken,
    /// Stable physical node identity retained by the selected Forge owner.
    node_id: wyrd_spec::vala::api::NodeId,
    /// Set only after every supervised Forge task joins before the process deadline.
    supervision_drained: Arc<AtomicBool>,
    /// Coordinator readiness published by the supervised planning loop.
    coordinator_ready: bifrost_oracle::forge::ForgeRoleReadiness,
    /// Worker readiness published only after durable recovery completes.
    worker_ready: bifrost_oracle::forge::ForgeRoleReadiness,
}

impl Forge {
    /// Composes exactly the Forge capabilities selected by the process target.
    #[must_use]
    pub fn new(
        coordinator: Option<Arc<ForgeCoordinator>>,
        worker: Option<Arc<ForgeWorker>>,
        shutdown: CancellationToken,
        node_id: wyrd_spec::vala::api::NodeId,
    ) -> Self {
        Self {
            coordinator,
            worker,
            shutdown,
            node_id,
            supervision_drained: Arc::new(AtomicBool::new(false)),
            coordinator_ready: bifrost_oracle::forge::ForgeRoleReadiness::detached(),
            worker_ready: bifrost_oracle::forge::ForgeRoleReadiness::detached(),
        }
    }

    /// Returns the handle the supervised coordinator loop publishes into.
    #[must_use]
    pub fn coordinator_readiness(&self) -> bifrost_oracle::forge::ForgeRoleReadiness {
        self.coordinator_ready.clone()
    }

    /// Returns the handle the supervised worker loop publishes into.
    #[must_use]
    pub fn worker_readiness(&self) -> bifrost_oracle::forge::ForgeRoleReadiness {
        self.worker_ready.clone()
    }

    /// Borrows the selected coordinator.
    #[must_use]
    pub const fn coordinator(&self) -> Option<&Arc<ForgeCoordinator>> {
        self.coordinator.as_ref()
    }

    /// Borrows the selected worker.
    #[must_use]
    pub const fn worker(&self) -> Option<&Arc<ForgeWorker>> {
        self.worker.as_ref()
    }

    /// Borrows the token every selected Forge capability stops on.
    #[must_use]
    pub const fn shutdown_token(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Signals selected Forge capabilities to stop accepting work.
    ///
    /// Routing closes before the token is cancelled: a role that is losing its
    /// authority must stop being advertised on `/readyz` ahead of the loops
    /// noticing, and the close is terminal so a loop still running cannot
    /// republish readiness on its way out.
    pub fn begin_shutdown(&self) {
        self.coordinator_ready.close();
        self.worker_ready.close();
        self.shutdown.cancel();
    }

    /// Records the production supervisor's bounded join result exactly once.
    pub fn mark_supervision_drained(&self, drained: bool) {
        self.supervision_drained.store(drained, Ordering::Release);
    }

    /// Returns whether every selected Forge supervisor joined without deadline abort.
    fn supervision_drained(&self) -> bool {
        self.supervision_drained.load(Ordering::Acquire)
    }
}

/// Process-wide composition root for every Bifrost capability.
///
/// This owner is the only place where the catalog, resource graph, Gate, and
/// selected Scribe, Forge, and Oracle runtimes are retained together. Routes
/// and lifecycle owners borrow narrow capabilities from this graph; they never
/// reconstruct sibling state from [`AppState`].
#[derive(Clone)]
pub struct Bifrost {
    /// The one public authentication, admission, and dispatch owner.
    gate: ServerGate,
    /// Selected Scribe runtime, when this process owns the role.
    scribe: Option<Arc<Scribe>>,
    /// Selected Forge runtime, when this process owns a coordinator or worker.
    forge: Option<Arc<Forge>>,
    /// Selected Oracle runtime, when this process owns the role.
    oracle: Option<Arc<Oracle>>,
    /// Process-wide streaming bulk-load capability, present whenever this
    /// process carries a Bifrost catalog.
    bulk_ingest: Option<Arc<BulkIngest>>,
    /// This node's one Bifrost storage owner, shared by every co-located role.
    ///
    /// `None` only for the ownerless unit-test shell, which composes no role and
    /// therefore performs no object I/O at all.
    storage: Option<Arc<bifrost_oracle::storage::BifrostStorage>>,
    /// Process-wide encoded-body admission shared by every transport edge.
    transport: bifrost_oracle::limits::BifrostTransportAdmission,
    /// Verifier shared by public Gate work and the private peer service.
    token_verifier: Arc<TokenVerifier>,
    /// Retained forwarder, reachable by the private peer inbound handler.
    query_forwarder: Option<Arc<crate::oracle::ReadyOracleForwarder>>,
    /// Lifecycle routing retained by every query ingress, regardless of local role.
    query_controls: Option<crate::oracle::RunningQueryControls>,
    /// Read-only proof handle for test-tier inspection of the production graph.
    #[cfg(any(test, feature = "test-support"))]
    test_resources: Option<BifrostRoleResources>,
    /// Catalog reachable by an ownerless unit-test shell that selects no role.
    ///
    /// A production process only ever reaches the catalog through its selected
    /// Scribe or Oracle runtime. An in-crate unit test exercises the catalog
    /// service functions without composing either role, so the shell retains the
    /// already-built test catalog here and [`Bifrost::catalog`] falls back to it
    /// when no role owns one.
    #[cfg(any(test, feature = "test-support"))]
    test_catalog: Option<Arc<BifrostCatalog>>,
    /// The process Scribe outbox every Scribe-bound write stages on; the
    /// ownerless unit-test shell's reaches no Scribe.
    scribe_outbox: Arc<ScribeOutbox>,
    /// This server's one tenant span sink over [`Self::scribe_outbox`], whose
    /// permit pool caps the copies it holds unwritten; its request edges bind
    /// it to every request they open.
    ///
    /// `None` only for the ownerless unit-test shell.
    tenant_spans: Option<Arc<ServerSpanSink>>,
    /// Process-local test-tier query stream fault controller shared by every
    /// consumer bound to this [`Bifrost`] instance.
    #[cfg(any(test, feature = "test-support"))]
    query_stream_fault: QueryStreamFaultController,
    /// The process membership poller every role, forwarder, and the Scribe
    /// outbox read through; stopped only after every role has drained.
    ///
    /// `None` only for the ownerless unit-test shell, which has no membership.
    membership_poller: Option<Arc<ClusterTask>>,
}

/// The outbox of an ownerless unit-test shell, which composes no Scribe for
/// it to reach; every write it stages is counted lost.
///
/// # Panics
/// Panics when called outside a Tokio runtime, because the outbox writer
/// task is spawned immediately.
#[cfg(any(test, feature = "test-support"))]
fn shell_outbox() -> Arc<ScribeOutbox> {
    wyrd_server_outbox::ScribeSink::outbox(
        None,
        bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
    )
}

/// Complete immutable composition retained by one published [`Bifrost`].
///
/// The values travel together because they are derived once, in boot order,
/// from the same resource graph; passing them positionally would let a future
/// caller silently transpose the two `Arc`-shaped role runtimes.
pub struct BifrostComposition {
    /// The one public Gate composed from the boot-validated dependency graph.
    pub gate: ServerGate,
    /// Selected Scribe runtime, when this process owns the role.
    pub scribe: Option<Arc<Scribe>>,
    /// Selected Forge runtime, when this process owns a coordinator or worker.
    pub forge: Option<Arc<Forge>>,
    /// Selected Oracle runtime, when this process owns the role.
    pub oracle: Option<Arc<Oracle>>,
    /// Process-wide streaming bulk-load capability, present whenever this
    /// process carries a Bifrost catalog.
    pub bulk_ingest: Option<Arc<BulkIngest>>,
    /// This node's one Bifrost storage owner, shared by every co-located role.
    pub bifrost_storage: Arc<bifrost_oracle::storage::BifrostStorage>,
    /// Process-wide encoded-body admission shared by every transport edge.
    pub transport: bifrost_oracle::limits::BifrostTransportAdmission,
    /// Verifier shared by public Gate work and the private peer service.
    pub token_verifier: Arc<TokenVerifier>,
    /// Canonical ready-Oracle selector and authenticated private forwarder.
    pub query_forwarder: Option<Arc<crate::oracle::ReadyOracleForwarder>>,
    /// Shared local controls or remote-only routing for a forwarding ingress.
    pub query_controls: Option<crate::oracle::RunningQueryControls>,
    /// The process Scribe outbox, routed to the local or a peer Scribe.
    pub scribe_outbox: Arc<ScribeOutbox>,
    /// The one process membership poller for the shared cluster registry.
    pub membership_poller: ClusterTask,
    /// Already-composed production resources exposed only to the test tier.
    #[cfg(any(test, feature = "test-support"))]
    pub resources: Option<BifrostRoleResources>,
}

impl Bifrost {
    /// Drops every cached range/segment entry on this node's Bifrost storage so
    /// a test read barrier observes a real object-store ranged read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_data_cache_for_test(&self) {
        if let Some(storage) = &self.storage {
            storage.clear_data_cache_for_test();
        }
    }

    /// Assembles the complete immutable process composition before publication.
    pub fn assembled(composition: BifrostComposition) -> Arc<Self> {
        let BifrostComposition {
            gate,
            scribe,
            forge,
            oracle,
            bulk_ingest,
            bifrost_storage,
            transport,
            token_verifier,
            query_forwarder,
            query_controls,
            scribe_outbox,
            membership_poller,
            #[cfg(any(test, feature = "test-support"))]
            resources,
        } = composition;
        Arc::new(Self {
            gate,
            scribe,
            forge,
            oracle,
            bulk_ingest,
            storage: Some(bifrost_storage),
            transport,
            token_verifier,
            query_forwarder,
            query_controls,
            #[cfg(any(test, feature = "test-support"))]
            test_resources: resources,
            #[cfg(any(test, feature = "test-support"))]
            test_catalog: None,
            #[cfg(any(test, feature = "test-support"))]
            query_stream_fault: QueryStreamFaultController::default(),
            tenant_spans: Some(Arc::new(ServerSpanSink::new(Arc::clone(&scribe_outbox)))),
            scribe_outbox,
            membership_poller: Some(Arc::new(membership_poller)),
        })
    }

    /// Builds an ownerless unit-test shell for non-Bifrost route fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn test_shell(token_verifier: Arc<TokenVerifier>) -> Arc<Self> {
        Arc::new(Self {
            storage: None,
            gate: ServerGate::without_scribe(
                bifrost_oracle::gate::auth::ingest_auth_interceptor(Arc::clone(&token_verifier)),
                bifrost_oracle::limits::IngestLimits::default(),
            ),
            scribe: None,
            forge: None,
            oracle: None,
            bulk_ingest: None,
            transport: bifrost_oracle::limits::BifrostTransportAdmission::for_tests(),
            token_verifier,
            query_forwarder: None,
            query_controls: None,
            test_resources: None,
            test_catalog: None,
            query_stream_fault: QueryStreamFaultController::default(),
            scribe_outbox: shell_outbox(),
            tenant_spans: None,
            membership_poller: None,
        })
    }

    /// Builds an ownerless unit-test shell that can still reach one catalog.
    ///
    /// The in-crate `bifrost::service` tests call the catalog service functions
    /// directly against the shared repository-managed Postgres catalog. They compose no
    /// Scribe or Oracle runtime, so the shell retains the catalog itself and
    /// [`Self::catalog`] resolves to it. Everything else matches
    /// [`Self::test_shell`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn test_shell_with_catalog(
        token_verifier: Arc<TokenVerifier>,
        catalog: Arc<BifrostCatalog>,
    ) -> Arc<Self> {
        let scribe_outbox = shell_outbox();
        let bulk_ingest = Some(Arc::new(BulkIngest::new(
            Arc::clone(&catalog),
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default()),
            Arc::clone(&scribe_outbox) as Arc<dyn bifrost_oracle::gate::GateAudit>,
            bifrost_oracle::bulk::BulkIngestConfig::default(),
        )));
        Arc::new(Self {
            storage: None,
            gate: ServerGate::without_scribe(
                bifrost_oracle::gate::auth::ingest_auth_interceptor(Arc::clone(&token_verifier)),
                bifrost_oracle::limits::IngestLimits::default(),
            ),
            scribe: None,
            forge: None,
            oracle: None,
            bulk_ingest,
            transport: bifrost_oracle::limits::BifrostTransportAdmission::for_tests(),
            token_verifier,
            query_forwarder: None,
            query_controls: None,
            test_resources: None,
            test_catalog: Some(catalog),
            query_stream_fault: QueryStreamFaultController::default(),
            scribe_outbox,
            tenant_spans: None,
            membership_poller: None,
        })
    }

    /// Builds a unit-test Bifrost shell with a custom query dispatcher attached
    /// to Gate so tests can suspend or stream through real `stream_query` and
    /// gRPC/HTTP adapters without booting a full Oracle runtime.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn test_shell_with_query_dispatch(
        token_verifier: Arc<TokenVerifier>,
        catalog: Arc<BifrostCatalog>,
        query: Arc<dyn bifrost_oracle::oracle::OracleQueryDispatch>,
    ) -> Arc<Self> {
        let scribe_outbox = shell_outbox();
        let bulk_ingest = Some(Arc::new(BulkIngest::new(
            Arc::clone(&catalog),
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default()),
            Arc::clone(&scribe_outbox) as Arc<dyn bifrost_oracle::gate::GateAudit>,
            bifrost_oracle::bulk::BulkIngestConfig::default(),
        )));
        Arc::new(Self {
            storage: None,
            gate: ServerGate::without_scribe(
                bifrost_oracle::gate::auth::ingest_auth_interceptor(Arc::clone(&token_verifier)),
                bifrost_oracle::limits::IngestLimits::default(),
            )
            .with_query_dispatch(query),
            scribe: None,
            forge: None,
            oracle: None,
            bulk_ingest,
            transport: bifrost_oracle::limits::BifrostTransportAdmission::for_tests(),
            token_verifier,
            query_forwarder: None,
            query_controls: None,
            test_resources: None,
            test_catalog: Some(catalog),
            query_stream_fault: QueryStreamFaultController::default(),
            scribe_outbox,
            tenant_spans: None,
            membership_poller: None,
        })
    }

    /// Activates peer-mode Scribe and Oracle fences once the private listener serves.
    ///
    /// The serving owner calls this only after it has handed the bound peer
    /// listener to its serving task, so membership never names a socket that
    /// cannot answer. A role that fails leaves its own fence unready; the
    /// caller's terminal shutdown withdraws any role already activated.
    ///
    /// # Errors
    ///
    /// Returns the first role's [`BifrostBootError`] activation failure.
    pub async fn activate_peer_roles(&self) -> Result<(), BifrostBootError> {
        if let Some(scribe) = &self.scribe {
            scribe.activate().await?;
        }
        if let Some(oracle) = &self.oracle {
            oracle.activate().await?;
        }
        Ok(())
    }

    /// Borrows this runtime's process-local test-tier query stream fault
    /// controller.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn query_stream_fault(&self) -> &QueryStreamFaultController {
        &self.query_stream_fault
    }

    /// Borrows the selected Scribe runtime.
    #[must_use]
    pub const fn scribe(&self) -> Option<&Arc<Scribe>> {
        self.scribe.as_ref()
    }

    /// Reports whether the membership poller and every role heartbeat ended.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn membership_tasks_finished_for_test(&self) -> bool {
        self.membership_poller
            .as_ref()
            .is_none_or(|poller| poller.is_finished())
            && self
                .scribe
                .as_ref()
                .is_none_or(|scribe| scribe.heartbeat.is_finished())
            && self
                .oracle
                .as_ref()
                .is_none_or(|oracle| oracle.heartbeat.is_finished())
    }

    /// Borrows the process Scribe outbox every audit decision, gateway
    /// capture, span, and Verifier result stages on.
    #[must_use]
    pub const fn scribe_outbox(&self) -> &Arc<ScribeOutbox> {
        &self.scribe_outbox
    }

    /// Route this unit-test shell's staging to `outbox` instead.
    #[cfg(any(test, feature = "test-support"))]
    pub fn replace_scribe_outbox_for_test(&mut self, outbox: Arc<ScribeOutbox>) {
        self.scribe_outbox = outbox;
    }

    /// This server's tenant span sink, which its request edges bind to every
    /// request they open; absent only for the unit-test shell.
    pub fn tenant_span_sink(&self) -> Option<Arc<dyn wyrd_telemetry::TenantSpanSink>> {
        self.tenant_spans
            .as_ref()
            .map(|sink| Arc::clone(sink) as Arc<dyn wyrd_telemetry::TenantSpanSink>)
    }

    /// Start staging this server's platform diagnostics through `writer`.
    ///
    /// Boot calls this once, after the outbox exists, when self-collection is
    /// enabled; the unit-test shell has no span sink and ignores it.
    pub fn attach_diagnostics(&self, writer: DiagnosticWriter) {
        if let Some(sink) = &self.tenant_spans {
            sink.attach_diagnostics(writer);
        }
    }

    /// This server's platform diagnostic writer, when it self-collects.
    pub fn diagnostics(&self) -> Option<&DiagnosticWriter> {
        self.tenant_spans.as_ref()?.diagnostics()
    }

    /// Borrows the one public Gate.
    #[must_use]
    pub const fn gate(&self) -> &ServerGate {
        &self.gate
    }

    /// Borrows the verifier shared by public Gate work and the peer service.
    ///
    /// The private peer inbound handler authenticates through the same engine
    /// as public ingest; exposing the verifier here keeps that from becoming a
    /// third authentication path.
    #[must_use]
    pub fn token_verifier(&self) -> &TokenVerifier {
        &self.token_verifier
    }

    /// Borrows the shared verifier as an owner the peer boundary can retain.
    #[must_use]
    pub fn shared_token_verifier(&self) -> Arc<TokenVerifier> {
        Arc::clone(&self.token_verifier)
    }

    /// Borrows the retained ready-Oracle forwarder, when this process has one.
    ///
    /// Public SQL reaches the forwarder through the Gate dispatch seam. This
    /// accessor exists for the private peer inbound path, which executes an
    /// already-authorized forwarding context rather than beginning a public request.
    #[must_use]
    pub fn query_forwarder(&self) -> Option<&Arc<crate::oracle::ReadyOracleForwarder>> {
        self.query_forwarder.as_ref()
    }

    /// Exercises signed local forwarding with an ingress budget shorter than the request.
    ///
    /// The test seam changes only the signed input instant; the retained forwarder
    /// performs normal signature, context, replay and fence checks before execution.
    ///
    /// # Errors
    /// Returns role-unavailable for ownerless shells, or the normal acceptance error.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn query_with_signed_deadline_for_test(
        &self,
        context: bifrost_oracle::oracle::AuthorizedQueryContext,
        request: wyrd_spec::vala::api::BifrostQueryRequest,
        deadline_ms: i64,
    ) -> Result<bifrost_oracle::oracle::OracleQueryStream, wyrd_spec::vala::BifrostError> {
        Box::pin(
            self.query_forwarder
                .as_ref()
                .ok_or(wyrd_spec::vala::BifrostError::OracleRoleUnavailable)?
                .accept_with_deadline_for_test(context, request, deadline_ms),
        )
        .await
    }

    /// Borrows the test-only silent forwarding-peer switch of this replica.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn silent_forward_peer_for_test(&self) -> Option<&SilentForwardPeer> {
        self.query_forwarder
            .as_ref()
            .map(|forwarder| forwarder.silent_peer_for_test())
    }

    /// Borrows the selected Oracle runtime.
    #[must_use]
    pub const fn oracle(&self) -> Option<&Arc<Oracle>> {
        self.oracle.as_ref()
    }

    /// Borrows the process-wide Bifrost bulk-load capability, when this
    /// process carries a Bifrost catalog.
    #[must_use]
    pub const fn bulk_ingest(&self) -> Option<&Arc<BulkIngest>> {
        self.bulk_ingest.as_ref()
    }

    /// Borrows tenant-authorized lifecycle routing on local or forwarding-only ingress.
    #[must_use]
    pub fn query_controls(&self) -> Option<&crate::oracle::RunningQueryControls> {
        self.query_controls.as_ref()
    }

    /// Returns Scribe's exact tail service when this process owns Scribe.
    #[must_use]
    pub fn scribe_tail_service(&self) -> Option<Arc<FetchLiveTailService>> {
        self.scribe.as_ref().map(|runtime| runtime.tail_service())
    }

    /// Returns Oracle's private peer runtime when this process owns Oracle.
    #[must_use]
    pub fn oracle_peer_service(&self) -> Option<Arc<crate::oracle::OraclePeerRuntime>> {
        self.oracle
            .as_ref()
            .map(|runtime| Arc::clone(runtime.peer()))
    }

    /// The catalog cache listener, when this process holds a catalog.
    ///
    /// Oracle's cut cache serves only while this listener hears every
    /// `vala.file_list` change, and every node's cached table definitions
    /// follow the edits it hears; the future runs until `shutdown` and is
    /// registered with the process supervisor at startup.
    pub fn refresh_worker(&self, shutdown: CancellationToken) -> Option<EngineWorker> {
        let catalog = Arc::clone(self.catalog()?);
        Some((
            "bifrost_catalog_cache",
            Box::pin(async move { catalog.watch_cuts(shutdown).await }),
        ))
    }

    /// Starts the catalog cache listener now and primes Oracle's metadata
    /// caches behind it, returning the running listener as the worker the
    /// process supervises and what priming did.
    ///
    /// A process that serves no Oracle primes nothing and gets the worker
    /// [`Self::refresh_worker`] returns, not yet running. Dropping the worker
    /// stops the listener. Priming cannot fail startup; see
    /// [`bifrost_oracle::oracle::Oracle::prime_boot_metadata`].
    pub async fn primed_refresh_worker(
        &self,
        limits: &BootPrimingLimits,
        boot_started: Instant,
        postgres: &ServerPostgres,
        shutdown: &CancellationToken,
    ) -> (Option<EngineWorker>, Option<BootPrimingReport>) {
        let Some((name, listener)) = self.refresh_worker(shutdown.clone()) else {
            return (None, None);
        };
        let (Some(oracle), Some(directory)) = (self.oracle(), postgres.operator_pool()) else {
            return (Some((name, listener)), None);
        };
        let listener = AbortOnDropHandle::new(tokio::spawn(listener));
        let report = oracle
            .engine()
            .prime_boot_metadata(limits, boot_started, &directory, shutdown)
            .await;
        let worker = async move {
            // The supervisor must see a listener panic as the worker's own.
            if let Err(error) = listener.await
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
        };
        (Some((name, Box::pin(worker))), Some(report))
    }

    /// Borrows the shared catalog retained by the selected data owners.
    #[must_use]
    pub fn catalog(&self) -> Option<&Arc<BifrostCatalog>> {
        let selected = self
            .scribe
            .as_ref()
            .map(|scribe| &scribe.catalog)
            .or_else(|| self.oracle.as_ref().map(|oracle| &oracle.catalog));
        #[cfg(any(test, feature = "test-support"))]
        {
            selected.or(self.test_catalog.as_ref())
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            selected
        }
    }

    /// Borrows this node's one Bifrost storage owner.
    ///
    /// `None` only for the ownerless unit-test shell. Every co-located role in a
    /// composed process observes the identical pointer, so the node-wide
    /// request ceiling is shared rather than per-role. Storage has no shutdown
    /// step of its own: the shared owner drops with its last role.
    #[must_use]
    pub fn bifrost_storage(&self) -> Option<&Arc<bifrost_oracle::storage::BifrostStorage>> {
        self.storage.as_ref()
    }

    /// Borrows the shared role-resource graph retained by the selected owners.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resources(&self) -> Option<&BifrostRoleResources> {
        self.test_resources.as_ref()
    }

    /// Records that no production supervisor runs this graph's Forge tasks.
    ///
    /// An in-process test server composes Bifrost without `BoundServer::run`,
    /// so nothing spawns a supervised Forge task and nothing records the join
    /// that [`Self::shutdown`] requires; without this, every graceful drain
    /// refuses at that check and falls back to an abort that discards work
    /// Scribe already accepted. A no-op when Forge is not selected.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_unsupervised_for_test(&self) {
        if let Some(forge) = &self.forge {
            forge.mark_supervision_drained(true);
        }
    }

    /// Borrows the selected Forge runtime.
    #[must_use]
    pub fn forge(&self) -> Option<&Forge> {
        self.forge.as_deref()
    }

    /// Reports whether this process exposes a public serving capability.
    #[must_use]
    pub fn serves_api(&self) -> bool {
        self.scribe.is_some() || self.oracle.is_some()
    }

    /// Returns the physical node identity retained by one selected subsystem owner.
    #[must_use]
    pub fn node_id(&self) -> Option<wyrd_spec::vala::api::NodeId> {
        self.scribe
            .as_ref()
            .map(|scribe| scribe.registered_role.key.node_id)
            .or_else(|| {
                self.oracle
                    .as_ref()
                    .map(|oracle| oracle.registered_role.key.node_id)
            })
            .or_else(|| self.forge.as_ref().map(|forge| forge.node_id))
    }

    /// Returns the shared transport admission owner retained by Gate.
    #[must_use]
    pub fn transport_admission(&self) -> bifrost_oracle::limits::BifrostTransportAdmission {
        self.transport.clone()
    }

    /// Returns the shared root-health signal through one selected role capability.
    ///
    /// Forge is not a source here: it holds no memory or scratch capability, so
    /// a Forge-only target has no root ledger to report on.
    #[must_use]
    pub fn resource_health(&self) -> Option<bifrost_oracle::resources::BifrostResourceHealth> {
        self.scribe
            .as_ref()
            .map(|scribe| scribe.resources.health())
            .or_else(|| self.oracle.as_ref().map(|oracle| oracle.resources.health()))
    }

    /// Dispatches one authorized SQL request through Gate into the selected Oracle.
    ///
    /// # Errors
    /// Returns role-unavailable, admission, planning, or execution errors.
    pub async fn query_sql(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, wyrd_spec::vala::error::BifrostError> {
        self.gate().query_sql(context, request).await
    }

    /// Closes public admission and synchronously removes local readiness advertisement.
    pub fn begin_shutdown(&self) {
        self.gate.close();
        if let Some(bulk_ingest) = &self.bulk_ingest {
            bulk_ingest.begin_shutdown();
        }
        if let Some(oracle) = &self.oracle {
            oracle.start_draining();
        }
        if let Some(scribe) = &self.scribe {
            scribe.start_draining();
        }
        if let Some(forge) = &self.forge {
            forge.begin_shutdown();
        }
    }

    /// Drains every selected subsystem against one absolute deadline.
    ///
    /// The order is fixed and load-bearing: readiness and public admission
    /// close first, Forge supervision must already be quiesced, then the
    /// Oracle and then the Scribe owner and registry drain, and the membership
    /// poller stops last because draining roles and the earlier Scribe outbox
    /// drain read membership. Storage has no drain step: the shared storage
    /// owner simply drops once its last role does, so work a role already
    /// admitted keeps its object I/O until it finishes.
    ///
    /// Any failure along the way — unquiesced Forge supervision or a role
    /// drain error — runs the abort path for every selected role before
    /// returning, so a failed shutdown never leaves admission open.
    ///
    /// # Errors
    /// Returns a stable lifecycle failure when a selected role cannot remove
    /// readiness or drain by the deadline, or when Forge supervision has not
    /// joined, or when the membership poller does not stop by the deadline.
    pub async fn shutdown(
        &self,
        deadline: Instant,
    ) -> Result<BifrostShutdownReport, wyrd_spec::vala::error::BifrostError> {
        self.begin_shutdown();
        match self.drain_selected_owners(deadline).await {
            Ok(report) => {
                self.release_inventory();
                Ok(report)
            }
            Err(error) => {
                self.abort_selected_owners();
                Err(error)
            }
        }
    }

    /// Releases the storage owner's object recorder from the Scribe outbox.
    ///
    /// The outbox's local sink reaches this storage owner through the Scribe
    /// catalog, so a still-bound recorder would keep the owner alive after
    /// its last role. A released recorder refuses every later object
    /// mutation, so an abort that has not yet stopped a role loses no
    /// inventory fact silently: that role's mutation fails instead.
    fn release_inventory(&self) {
        if let Some(storage) = &self.storage {
            storage.recorder().release();
        }
    }

    /// Runs the ordered drain without owning the abort-on-failure decision.
    ///
    /// Split from [`Self::shutdown`] so every failure path leaves through one
    /// abort rather than repeating it at each `?`.
    ///
    /// # Errors
    /// Returns the first stable lifecycle failure the ordered drain reached.
    async fn drain_selected_owners(
        &self,
        deadline: Instant,
    ) -> Result<BifrostShutdownReport, wyrd_spec::vala::error::BifrostError> {
        let forge_drained = if let Some(forge) = &self.forge {
            if !forge.supervision_drained() {
                return Err(wyrd_spec::vala::error::BifrostError::Internal {
                    detail: "Forge supervision did not join before shutdown".to_owned(),
                });
            }
            true
        } else {
            false
        };
        if let Some(bulk_ingest) = &self.bulk_ingest {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !bulk_ingest.shutdown(remaining).await {
                return Err(wyrd_spec::vala::error::BifrostError::Internal {
                    detail: "Bifrost bulk ingest did not drain before shutdown deadline".to_owned(),
                });
            }
        }
        let oracle_drained = if let Some(oracle) = &self.oracle {
            selected_owner_completion(oracle.begin_shutdown().await.map_err(|_| {
                wyrd_spec::vala::error::BifrostError::RunningQueryControlUnavailable
            }))?;
            oracle.shutdown_owner(deadline).await?;
            oracle.shutdown_registry(deadline).await?;
            true
        } else {
            false
        };
        let scribe_drained = if let Some(scribe) = &self.scribe {
            selected_owner_completion(
                scribe
                    .begin_shutdown()
                    .await
                    .map_err(|_| wyrd_spec::vala::error::BifrostError::ScribeRoleUnavailable),
            )?;
            scribe.shutdown_owner(deadline).await?;
            scribe.shutdown_registry(deadline).await?;
            true
        } else {
            false
        };
        if let Some(poller) = &self.membership_poller {
            stop_role_task(poller, deadline, "membership poller").await?;
        }
        Ok(BifrostShutdownReport {
            scribe_drained,
            forge_drained,
            oracle_drained,
        })
    }

    /// Closes public admission and aborts selected role owners without claiming a flush.
    ///
    /// Signals cancellation and returns without waiting for any owner to
    /// settle. Repeated calls remain safe.
    pub fn abort(&self) {
        self.abort_selected_owners();
    }

    /// Closes the gate and cancels every selected owner.
    ///
    /// The one abort path, shared by the public seam and by every failed
    /// shutdown, so both cancel the same set of owners.
    fn abort_selected_owners(&self) {
        self.gate.close();
        if let Some(bulk_ingest) = &self.bulk_ingest {
            bulk_ingest.begin_shutdown();
        }
        if let Some(query) = &self.oracle {
            query.abort_shutdown();
        }
        if let Some(ingest) = &self.scribe {
            ingest.abort_shutdown();
        }
        if let Some(forge) = &self.forge {
            forge.begin_shutdown();
        }
        if let Some(poller) = &self.membership_poller {
            poller.abort();
        }
        self.release_inventory();
    }
}

/// Preserves a selected owner's concrete lifecycle failure without translating it to success.
fn selected_owner_completion(
    result: Result<(), wyrd_spec::vala::error::BifrostError>,
) -> Result<(), wyrd_spec::vala::error::BifrostError> {
    result
}

/// Structured completion summary for the selected Bifrost subsystem graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BifrostShutdownReport {
    /// A selected Scribe owner completed its bounded shutdown path.
    pub scribe_drained: bool,
    /// A selected Forge owner completed its bounded shutdown path.
    pub forge_drained: bool,
    /// A selected Oracle owner completed its bounded shutdown path.
    pub oracle_drained: bool,
}

impl BifrostShutdownReport {
    /// Returns the report for a teardown in which no subsystem drained.
    ///
    /// Two paths legitimately produce it. [`Bifrost::abort`] closes admission
    /// and cancels role owners without claiming a flush, so an aborted teardown
    /// drained nothing. A process topology that never runs the bounded Bifrost
    /// drain at all — a dedicated Forge worker, for instance — reports the same
    /// thing. Naming the value keeps those paths from open-coding an all-`false`
    /// literal whose meaning depends on the reader.
    #[must_use]
    pub const fn none_drained() -> Self {
        Self {
            scribe_drained: false,
            forge_drained: false,
            oracle_drained: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::selected_owner_completion;

    /// A selected owner's lifecycle error remains the composite shutdown result.
    ///
    /// # Panics
    /// Panics when the failure is replaced or swallowed.
    #[test]
    fn bifrost_shutdown_propagates_selected_owner_failures() {
        let failure = wyrd_spec::vala::error::BifrostError::ScribeRoleUnavailable;
        let result = selected_owner_completion(Err(failure.clone()));

        assert_eq!(result, Err(failure));
    }
}
