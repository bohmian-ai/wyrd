//! Real-socket Wyrd server test harness.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Range;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use wyrd_sql::OperatorPool;

use arrow::array::{Array, StringArray, StringViewArray};
use arrow::datatypes::{DataType, Field, Schema};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use base64::Engine as _;
use bifrost_oracle::catalog::{BifrostCatalog, TableRef, TenantTableBinding};
use bifrost_oracle::cluster::{ClusterRegistry, RoleTiming};
use bifrost_oracle::forge::{
    ForgeClock, ForgeClockControl, ForgeConfig, ForgeSchedulerTrigger, ForgeWorker,
    ForgeWorkerCompletionObserver, ForgeWorkerConfig,
};
use bifrost_oracle::limits::IngestLimits;
use bifrost_oracle::maintenance::{StagingFilePublisher, staging_file_channel};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::resources::{
    BifrostRole, BifrostRuntimeResources, ResourceSource, ScribeWorkerOverrides,
    SystemResourceSnapshot,
};
use bifrost_oracle::scribe::ScribeImpl;
use bifrost_oracle::scribe::admission::AdmissionConfig;
use bifrost_oracle::storage::BifrostStorage;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use ed25519_dalek::VerifyingKey;
use secrecy::{ExposeSecret, SecretString};
use tempfile::TempDir;
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;
use wyrd_auth::issuance::{TenantGrant, TokenExchangeSettings};
use wyrd_auth::issue_api_key::WyrdApiKey;
use wyrd_auth::seed::seed_builtin_roles_for_tenant;
use wyrd_auth_issue::IssuingKey;
use wyrd_auth_verify::WyrdAuthVerifySettings;
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::BuiltinEndpoints;
use wyrd_kms::{KmsBackendKind, KmsConfig};
use wyrd_queue::variant::variant_cell_to_json;
use wyrd_runtime::{Permission, PrincipalId, RbacCheck};
use wyrd_semver::VersionBlock;
use wyrd_server::boot::{BifrostExternalDependencies, BootedServer, StartInputs};
use wyrd_server::config::{IssuerEntry, WorkloadBindingEntry};
use wyrd_server::state::TestHooks;
use wyrd_server_auth::{SystemReadAuthority, SystemReadAuthorityError};
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_bifrost::config::{BifrostRuntimeRole, ForgeRuntimeConfig};
use wyrd_server_bifrost::data_root::BifrostDataRoot;
use wyrd_server_bifrost::{
    BifrostShutdownReport, BifrostTestControls, QueryStreamFault, ScribeCoordinationRuntime,
};
use wyrd_server_foundation::EngineWorker;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_foundation::{ServeMode, ServerTarget};
use wyrd_server_gateway::GatewayConfig;
use wyrd_server_platform::platform::builtins::BuiltinTables;
/// The runtime bounds [`WyrdTestServerBuilder::with_verification_runtime_limits_for_test`] takes.
pub use wyrd_server_verification::RuntimeLimits;
/// The hosted Verifier limits [`WyrdTestServerBuilder::with_verification_limits_for_test`] takes.
pub use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::operators::ProviderEndpoints;
/// The execution lane a journey selects hosted capacity by.
pub use wyrd_server_verification::telemetry::ExecutionMode;
/// Reserved Scribe outbox slots a journey holds to fill the server's
/// reserved share; dropping it releases them.
pub type ScribeReservation =
    wyrd_runtime::outbox::Reservation<wyrd_server_outbox::scribe_outbox::ScribeSink>;
use wyrd_server::{AppState, WyrdServer, WyrdServerConfig, build_router};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::NodeId;
use wyrd_telemetry::TelemetryGuard;
use wyrd_types::variant::variant_storage_type;

use crate::bifrost::ForgeObjectStoreControl;
use crate::bifrost::object_reads::ObjectReadProbe;

use wyrd_spec::auth::{
    Attribution, RoleSource, TokenAudience, TokenResponse, WorkloadFamily, WorkloadKind,
};
use wyrd_spec::card::verifier::{DriftBaselineState, DriftBaselineStatus};
use wyrd_spec::envelope::{CardKind, Spec};
use wyrd_spec::ids::{BindingId, CardName, CardUid};
use wyrd_spec::reference::CardRef;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    SubjectColumns, TrustedIssuerWrite, advance_authorization_revision, delete_role_binding,
    family_account_id, insert_api_key, insert_role_binding, insert_service_account,
    insert_trusted_issuer, insert_user, list_role_bindings, provision_system_principal,
    role_by_name, tenant_admin_principal_id, trusted_issuer_by_url, workload_binding_by_subject,
};
use wyrd_sql::queries::drift_baselines::DriftBaselineQueue;
use wyrd_storage::{BackendConfig, StorageHandle, StorageSettings};

use crate::time::ClockHandle;
use crate::verification::{VerificationFixture, VerificationFixtureError};

mod scribe_outbox;
use scribe_outbox::ScribeOutboxSetup;

/// Retained authorization history: the durable home of every decision.
const AUDIT_LOG: &str = "bifrost.system.audit_log";

/// Bound on every wait for staged audit to reach retained history.
const RETAINED_AUDIT_BUDGET: Duration = Duration::from_secs(90);

/// The fixed principal every retained-audit inspection query runs as.
///
/// Inspection reads go through the ordinary query entry, so Oracle records a
/// `bifrost.query.read_decision` for each one exactly as it would for a public
/// caller. Giving the inspector one stable identity is what lets a retained
/// count exclude the reads it performed itself, so counting read decisions
/// does not count the counting.
const AUDIT_INSPECTION_PRINCIPAL: Uuid = Uuid::from_u128(0x0AD1_7000_0000_0000_0000_0000_0000_0001);

/// The retained read-decision operation every Bifrost read commits.
const READ_DECISION: &str = "bifrost.query.read_decision";

/// Memory limit a harness node observes when a test injects no snapshot.
///
/// Every node in a test cluster is carved from the same fixed observation, so
/// role placement is the only thing that moves a node's derived plan. The
/// constant is public because a test that pins two Oracle replicas to one
/// durable admission ceiling has to name the limit its shared cap derives from.
pub const HARNESS_NODE_MEMORY_LIMIT_BYTES: usize = 3 * 1024 * 1024 * 1024;

/// Renders one retained audit cell as text: a text column (`Utf8`, or the
/// `Utf8View` a SQL `CAST(... AS VARCHAR)` plans as) as its value and the
/// Variant `detail` column as its JSON text, so assertions parse it like any
/// other JSON. A null cell is `None`.
///
/// # Errors
/// Returns [`WyrdTestServerError::Audit`] when the column is neither text nor
/// Variant, or a Variant cell does not decode.
fn audit_cell_text(column: &dyn Array, row: usize) -> Result<Option<String>, WyrdTestServerError> {
    if column.is_null(row) {
        return Ok(None);
    }
    if let Some(text) = column.as_any().downcast_ref::<StringArray>() {
        return Ok(Some(text.value(row).to_owned()));
    }
    if let Some(text) = column.as_any().downcast_ref::<StringViewArray>() {
        return Ok(Some(text.value(row).to_owned()));
    }
    if column.data_type() != &variant_storage_type() {
        return Err(WyrdTestServerError::Audit(
            "retained audit projection is neither text nor Variant".to_owned(),
        ));
    }
    let value = variant_cell_to_json(column, row).map_err(|violation| {
        WyrdTestServerError::Audit(format!(
            "retained audit detail does not decode: {violation:?}"
        ))
    })?;
    Ok(Some(value.to_string()))
}

/// Separates a serve-task join failure from the server's own terminal outcome.
///
/// The load-bearing case is [`tokio::task::JoinError::is_panic`]: a panic on the
/// serve stack unwinds a `tokio-runtime-worker` thread that libtest never
/// attributes, so discarding the join result lets a panicking run finish green.
/// Returning it as [`WyrdTestServerError::Join`] makes every teardown seam that
/// joins the serve task fail loudly instead. The inner `Result` is the server's
/// own outcome and is left to the caller, which decides whether a terminal exit
/// is expected.
///
/// # Errors
/// Returns [`WyrdTestServerError::Join`] when the serve task panicked or was
/// cancelled before producing an outcome.
fn serve_task_outcome(
    join: Result<Result<BifrostShutdownReport, wyrd_server::BootExit>, tokio::task::JoinError>,
) -> Result<Result<BifrostShutdownReport, wyrd_server::BootExit>, WyrdTestServerError> {
    join.map_err(|error| WyrdTestServerError::Join(format!("bound serve task: {error}")))
}

/// Wyrd server test harness supporting in-process and real-socket modes.
///
/// # Test controls
///
/// Client journeys in every SDK steer the server through exactly three
/// controls, each driving the production code path rather than a substitute:
///
/// - [`flush_bifrost`](Self::flush_bifrost) publishes every accepted row now,
///   so the next query sees it;
/// - [`wait_for_baseline`](Self::wait_for_baseline) returns once a Drift
///   Verifier's fitted baseline is ready, or fails at its deadline with the
///   last observed baseline state;
/// - [`make_binding_due`](Self::make_binding_due) makes a binding's schedule
///   due now.
///
/// The Python and TypeScript test servers project these three and nothing
/// else that steers or inspects server state. The remaining public methods are
/// runtime-only facilities for the Rust server, Bifrost, and reliability
/// tiers; they are not part of the SDK test contract.
pub struct WyrdTestServer {
    inner: WyrdTestServerInner,
    mode: Mode,
    shutdown_token: Option<CancellationToken>,
    /// Serve task for a bound server, yielding the production Bifrost drain
    /// outcome so teardown seams can assert what actually drained.
    serve_handle: Option<JoinHandle<Result<BifrostShutdownReport, wyrd_server::BootExit>>>,
    /// Optional fixed HTTP/gRPC addresses reserved by a multi-node harness.
    requested_bind: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    /// Peer identity this server presents and verifies on the private plane.
    peer_tls: Option<TestBifrostPeerTls>,
    /// Public native TLS identity and the trust root its readiness probe
    /// verifies it against.
    server_tls: Option<TestBifrostPeerTls>,
    /// Optional synchronous dispatch hook installed on the native TLS listener.
    public_dispatch: Option<wyrd_server::PublicDispatch>,
    /// Retains generated peer PEM files for as long as this server exists.
    _peer_tls_root: Option<Arc<TempDir>>,
    /// Exact private peer address this server binds and advertises.
    peer_bind: Option<std::net::SocketAddr>,
    /// Test-only readiness failure requested by the builder.
    readiness_failure: bool,
    /// Optional test-only serve task that ignores cancellation until aborted.
    stalled_drain_for_test: Option<Arc<AtomicBool>>,
    /// Test-only request to panic the bound serve task after its drain returns.
    serve_task_panic_for_test: bool,
    /// The configuration [`AppState::start`] composed this server from,
    /// which a bound server serves under with its listener addresses.
    config: Box<WyrdServerConfig>,
    /// Engine-owned background work startup returned, run by the bound
    /// production supervisor; an unbound server leaves its caches cold.
    /// The mutex only makes the `Send` futures shareable with Python's
    /// thread-safe wrapper; binding takes them through `&mut self`.
    workers: std::sync::Mutex<Vec<EngineWorker>>,
    /// Whether this server's Bifrost owner has been drained or aborted.
    ///
    /// Set when a bound production serve task returns its drain report, or
    /// when [`Self::settle_lifecycle`] completes a clean Bifrost drain or abort
    /// itself, so teardown never releases the fixture under live role work and
    /// never drains the same owner twice.
    bifrost_settled: bool,
}

/// Bounded graceful budget for each teardown stage: the serve-task drain and
/// the Bifrost shutdown that follows it. Expiry falls through to an abort.
const TEARDOWN_BUDGET: Duration = Duration::from_secs(2);

/// Resources one running test server owns until it shuts down.
///
/// Holding the guards here ties every temporary directory, data root, and
/// fixture handle to the server's lifetime, so nothing is removed while a
/// background task may still read it.
struct WyrdTestServerInner {
    /// The `[kms]` configuration this server booted with; restarts and
    /// replicas inherit it unless their builder supplies another.
    kms: KmsConfig,
    /// Lifetime guard of the generated `[kms]` key directory, when used.
    kms_dir: Option<Arc<TempDir>>,
    /// Lifetime guard retained only for local storage-backed servers.
    storage_root: Option<Arc<TempDir>>,
    /// Lifetime guard for a harness-created Bifrost data directory.
    bifrost_data_dir: Arc<TempDir>,
    /// The directory [`Self::bifrost_data_root`] was prepared over: the
    /// caller's durable root when one was mounted, else
    /// [`Self::bifrost_data_dir`]. A restart reopens exactly this path.
    bifrost_data_path: std::path::PathBuf,
    /// Exclusive owner of this server's one Bifrost data root.
    bifrost_data_root: BifrostDataRoot,
    state: AppState,
    router: axum::Router,
    issuing_key: Arc<IssuingKey>,
    api_key: SecretString,
    forge_publisher: StagingFilePublisher,
    /// Redux catalog retained for test-only built-in provisioning.
    bifrost_catalog: Arc<BifrostCatalog>,
    /// Manual wall-clock control shared by Forge fixtures derived from this server.
    forge_clock: ForgeClockControl,
    /// Trigger that wakes the real supervised Forge scheduler.
    forge_scheduler_trigger: ForgeSchedulerTrigger,
    /// Passive controls retained by the actual production-composed Forge object store.
    forge_object_store: Option<Arc<ForgeObjectStoreControl>>,
    /// Ranged-read probe wrapping this server's Bifrost object store.
    object_reads: Arc<ObjectReadProbe>,
    /// Process composition selected for this test server.
    forge_process_role: ServerTarget,
    /// Stable identity assigned to this server process.
    node_id: NodeId,
    /// Whether this server runs the verification runtime once bound.
    verification_runtime: bool,
    /// Every notification-backed schema stall armed, newest last.
    ///
    /// Retained so a journey holding several stalled queries can still resolve
    /// each one's lifecycle probe by its identity.
    query_stream_stall: std::sync::Mutex<Vec<Arc<wyrd_server_bifrost::QueryStreamStall>>>,
    /// Sole owner of the dedicated Scribe coordination runtime this server composed.
    ///
    /// The harness calls `compose_bifrost` directly, so a bound test server
    /// builds the same dedicated executor production does and must retain the
    /// same single owner. Declared last so struct drop order releases it after
    /// `state`, which is the order production teardown also takes.
    _coordination_runtime: ScribeCoordinationRuntime,
    /// Sole owner of the dedicated Forge compaction runtime this server composed.
    ///
    /// Retained for the same reason as the coordination runtime above, and
    /// released in the same struct drop order: an admitted plan runner must not
    /// be abandoned between writing its outputs and Preparing its operation.
    _compaction_runtime: wyrd_server_bifrost::ForgeCompactionRuntime,
    /// Optional test-only request delay and cancellation observer shared
    /// across both in-process and bound HTTP routers.
    request_gate: Option<Arc<crate::request_gate::RequestGate>>,
    /// Postgres fixture whose ephemeral database this server uses.
    ///
    /// Declared after every runtime owner so struct drop order releases the
    /// database last: dropping it force-terminates every remaining backend,
    /// and a still-running Oracle that loses its database aborts the process.
    fixture: Arc<PgFixture>,
}

/// Concrete lifecycle evidence returned after one test server stops.
#[derive(Debug)]
pub struct ServerShutdownInspection {
    /// Final Scribe ownership snapshot when this process hosted Scribe.
    pub scribe: Option<bifrost_oracle::scribe::telemetry::ScribeInspectionSnapshot>,
    /// Admitted append requests Scribe still owned once the serve task joined.
    ///
    /// Read after the production drain, so a nonzero count is an accepted
    /// append that survived shutdown rather than one still being acknowledged.
    pub scribe_inflight: u64,
    /// Whether the bound listener supervisor joined successfully.
    pub listeners_stopped: bool,
    /// Supervisor join handles still retained after shutdown.
    pub supervised_tasks: u64,
}

/// Exact query-owned resources inspected by test-tier cancellation journeys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BifrostQueryResourceSnapshot {
    /// Durable Oracle admission slot units currently retained.
    pub admission_slots: u64,
    /// Parent-governed bytes currently retained by Oracle queries.
    pub memory_bytes: u64,
    /// Local leader or peer-worker slot units currently retained.
    pub peer_slots: u64,
}

/// Production-owner Oracle residual state captured without a test adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OracleRuntimeInspection {
    /// Queries holding local admission grants.
    pub active_queries: u64,
    /// Queries waiting for local admission.
    pub queued_queries: u64,
    /// Memory bytes reserved by active queries.
    pub reserved_memory_bytes: u64,
    /// Peer reservations executing worker streams.
    pub peer_running: u64,
    /// Analytical graph grants a leader's admit stream still holds open.
    pub held_grants: u64,
    /// Scribe outbox writes, audit decisions included, still in flight.
    pub scribe_pending: u64,
    /// Active Oracle-owned process/query scratch directories.
    pub spill_directories: u64,
    /// Regular files beneath the Oracle-owned scratch prefix.
    pub spill_files: u64,
    /// Exact regular-file bytes beneath the Oracle-owned scratch prefix.
    pub spill_file_bytes: u64,
}

/// One exact current Iceberg data-file identity observed through Forge discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeDataFileInspection {
    /// Catalog path referenced by the current snapshot.
    pub path: String,
    /// Compressed Parquet bytes recorded in the manifest.
    pub bytes: u64,
}

/// One `vala.file_list` row exactly as the publication columns store it.
///
/// The decoding into [`PublishedHotFileInspection`] is deliberately separate:
/// this type is the SQL shape, and refusing a negative width or an undecodable
/// promotion record happens once, on the way out of it.
#[derive(sqlx::FromRow)]
struct PublishedHotFileRow {
    /// Durable row identity.
    id: uuid::Uuid,
    /// Deterministic object key.
    file_path: String,
    /// Recorded object bytes.
    file_size: i64,
    /// Recorded row count.
    row_count: i64,
    /// Zero-based artifact ordinal.
    file_ordinal: i16,
    /// Lowercase SHA-256 of the object.
    file_checksum: Option<String>,
    /// Stored promotion evidence.
    promotion_record: serde_json::Value,
    /// Inclusive lower WAL bound the publication set recorded.
    wal_lsn_min: i64,
    /// Inclusive upper WAL bound the publication set recorded.
    wal_lsn_max: i64,
}

/// One committed Scribe hot object as `vala.file_list` recorded it.
///
/// This is the fenced row plus the promotion evidence published with it, so a
/// production test can compare what Scribe committed against the object that
/// exists without reconstructing either from the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedHotFileInspection {
    /// Durable `file_list` row identity.
    pub id: uuid::Uuid,
    /// Deterministic object key the row names.
    pub object_key: String,
    /// Exact object bytes recorded at publication.
    pub file_size: u64,
    /// Rows the object contains.
    pub row_count: u64,
    /// Zero-based artifact ordinal within its publication set.
    pub file_ordinal: i16,
    /// Lowercase SHA-256 of the published object.
    pub file_checksum: String,
    /// Typed promotion evidence committed in the same transaction.
    pub promotion_record: bifrost_oracle::vortex::promotion::ScribePublishedHotFileV1,
    /// Inclusive lower WAL bound the publication set recorded.
    ///
    /// The bound spans every member the publishing claim merged, so it is an
    /// envelope over the node-global WAL counter rather than a statement about
    /// which members the object owns.
    pub wal_lsn_min: u64,
    /// Inclusive upper WAL bound the publication set recorded.
    pub wal_lsn_max: u64,
}

/// Durable pre-snapshot Forge workflow state for one tenant table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeWorkflowInspection {
    /// Durable strategy/state pairs in creation order.
    pub tasks: Vec<(String, String)>,
    /// Tasks retaining active claims.
    pub active_claims: u64,
    /// Distinct non-terminal attempts.
    pub active_attempts: u64,
    /// Durable staging files not yet represented by an Iceberg fold.
    pub uncompacted_staging_files: u64,
}

/// Exact baseline-derived files consumed and produced by one Forge rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeRewriteComparison {
    /// Planned baseline files removed from the current snapshot.
    pub input_files: Vec<ForgeDataFileInspection>,
    /// Checked input byte total.
    pub input_bytes: u64,
    /// New replacement files referenced by the current snapshot.
    pub output_files: Vec<ForgeDataFileInspection>,
    /// Checked output byte total.
    pub output_bytes: u64,
}

enum Mode {
    InProcess,
    Bound {
        addr: std::net::SocketAddr,
        base_url: String,
        grpc_addr: std::net::SocketAddr,
        /// `https` behind native TLS, otherwise `http`.
        scheme: &'static str,
    },
}

/// Builder for [`WyrdTestServer`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent builder opt-in"
)]
pub struct WyrdTestServerBuilder {
    storage_settings: Option<StorageSettings>,
    /// Prebuilt storage handle to share instead of constructing one from
    /// `storage_settings`.
    storage_handle: Option<Arc<StorageHandle>>,
    access_ttl: Option<ChronoDuration>,
    auth_verify_settings: Option<WyrdAuthVerifySettings>,
    trusted_issuer_configs: Vec<IssuerEntry>,
    workload_binding_configs: Vec<WorkloadBindingEntry>,
    /// `Mcp` Card files registered at startup for the fixture tenant.
    mcp_registration_cards: Vec<std::path::PathBuf>,
    forge_interval: Duration,
    /// Executor slots composed into the production Forge worker.
    wal_sync_delay: Duration,
    scribe_admission: Option<AdmissionConfig>,
    /// One immutable lowerable limits snapshot shared by the test server's ingest owners.
    scribe_ingest_limits: IngestLimits,
    /// Bounds of the bound server's Scribe outbox, defaults where unset.
    scribe_outbox: ScribeOutboxSetup,
    /// Explicit Scribe worker counts; omitted ones derive from effective CPU.
    scribe_workers: ScribeWorkerOverrides,
    /// Optional `bifrost.resources.effective_cpu` cap on the injected CPU.
    effective_cpu_cap: Option<usize>,
    /// Optional projection of production Scribe rotation limits for real-server journeys.
    scribe_geometry_for_test: Option<bifrost_oracle::scribe::geometry::ScribeGeometry>,
    /// Optional faults installed in the real Scribe persistence graph for journeys.
    scribe_persistence_faults_for_test:
        Option<bifrost_oracle::scribe::persistence::PersistenceFaults>,
    /// Optional accelerated role cadence for heartbeat-specific journeys.
    role_timing: Option<RoleTiming>,
    /// Stable node identity retained when a cluster restarts this builder.
    node_id: Option<NodeId>,
    /// Closed role set constructed for this server instance.
    bifrost_roles: BTreeSet<BifrostRuntimeRole>,
    /// Cluster-retained Bifrost data directory reused across restarts.
    bifrost_data_dir: Option<Arc<TempDir>>,
    /// Caller-owned durable Bifrost data root that outlives this process.
    ///
    /// A multi-process harness needs a root a restarted child re-mounts, which
    /// a process-local [`TempDir`] cannot be.
    bifrost_data_path: Option<std::path::PathBuf>,
    /// Complete process observations injected into the production resource policy.
    system_resources: Option<SystemResourceSnapshot>,
    /// Configured Oracle query slot units, replacing the memory-derived count.
    ///
    /// A journey that has to observe class saturation needs the admission
    /// capacity to be a stated number rather than whatever the injected memory
    /// envelope happens to divide into.
    oracle_query_slot_limit: Option<usize>,
    /// Scanned bytes that earn one Oracle execution partition, replacing the
    /// production default.
    ///
    /// Journey tables hold kilobytes, which the default sizes to one local
    /// partition; a journey proving distributed execution states a smaller
    /// value so its scans fan out.
    oracle_partition_scan_bytes: Option<u64>,
    /// Oracle queue and deadline bounds replacing the production defaults.
    ///
    /// A journey that proves queue or total-deadline expiry states short
    /// limits rather than waiting out the hour-scale production defaults.
    oracle_runtime: Option<wyrd_server_bifrost::config::OracleRuntimeConfig>,
    /// Process-installed production telemetry guard shared by every node.
    telemetry: Option<Arc<TelemetryGuard>>,
    /// Optional fixed HTTP/gRPC addresses used for truthful peer advertisement.
    bind_addrs: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    /// The loopback GitHub this server's App is configured against.
    github: Option<crate::github::GithubAppMock>,
    /// The loopback billing authority; `None` configures none.
    billing: Option<crate::billing::BillingSimulator>,
    /// Where deletion decisions are kept outside the database, and for how
    /// long backups keep data.
    deletion: wyrd_server::config::DeletionConfig,
    social: Option<wyrd_server::config::SocialConfig>,
    trusted_ingress: Option<(Vec<String>, String)>,
    /// Optional test-only request delay and cancellation observer.
    request_gate: Option<Arc<crate::request_gate::RequestGate>>,
    /// The deployment's public origin; `None` reads `WYRD_PUBLIC_URL` from
    /// the test process, as the server does, and falls back to its default.
    public_url: Option<String>,
    /// Directory holding the native TLS `tls.crt` and `tls.key`.
    server_tls: Option<TestBifrostPeerTls>,
    /// Optional synchronous dispatch hook installed on the native TLS listener.
    public_dispatch: Option<wyrd_server::PublicDispatch>,
    /// Whether the server self-collects its safe platform diagnostics.
    self_collect_server_traces: bool,
    /// The platform metrics backend the server reads fleet history from,
    /// boxed so the rarely set backend does not enlarge every builder future.
    platform_metrics: Option<Box<wyrd_server::config::PlatformMetricsConfig>>,
    /// Optional production-shaped Oracle server identity and peer trust paths.
    /// Peer identity for this server; provisioned by the builder when absent.
    peer_tls: Option<TestBifrostPeerTls>,
    /// Temporary root retaining generated peer PEM files for this server's life.
    peer_tls_root: Option<Arc<TempDir>>,
    /// Exact private peer address this server binds and advertises.
    peer_bind: Option<std::net::SocketAddr>,
    /// Production Forge process role used by bound test servers.
    forge_process_role: ServerTarget,
    /// Optional observer of successful supervised worker completions.
    forge_completion_observer: Option<ForgeWorkerCompletionObserver>,
    /// Optional test-only Forge catalog wrapper.
    forge_catalog: Option<Arc<dyn iceberg::Catalog>>,
    /// Optional complete Forge limit profile.
    forge_config: Option<ForgeConfig>,
    /// Force readiness failure after listeners are bound for rollback tests.
    readiness_failure: bool,
    /// Compose the server with no token verifier configured.
    omit_token_verifier: bool,
    /// Optional non-default edge limits applied to the composed `AppState`.
    limits: Option<wyrd_server_foundation::LimitsConfig>,
    /// Built-in provider base URLs of an attached HTTP gateway engine; `None`
    /// keeps the default engine that dispatches nothing.
    gateway_endpoints: Option<BuiltinEndpoints>,
    /// Mock Slack and PagerDuty endpoints; `None` keeps the public ones.
    provider_endpoints: Option<ProviderEndpoints>,
    /// Address and token variable the declared test Vault backend uses.
    ///
    /// `None` keeps the unreachable default address and the default token
    /// variable, which is what every journey that never resolves a Vault
    /// credential wants.
    gateway_vault_backend: Option<(Url, String)>,
    /// Price catalog config of the attached gateway; `None` points the
    /// refresh at an unreachable local address so offline tests never reach
    /// the public catalog. Boxed so the builder, which journeys hold across
    /// awaits, stays small.
    gateway_price_catalog: Option<Box<wyrd_server_gateway::GatewayPriceCatalogConfig>>,
    /// Replace the serve task with a cancellation-resistant test task.
    stalled_drain_for_test: Option<Arc<AtomicBool>>,
    /// Optional bounded drain budget copied into the bound server's config.
    shutdown_drain_for_test: Option<Duration>,
    /// Proxy every runtime Postgres pool dials instead of the database.
    postgres_proxy_for_test: Option<Arc<crate::listener_stall::ListenerStallProxy>>,
    /// Whether the bound server composes its verification runtime.
    verification_runtime: bool,
    /// Storage I/O bounds this server's one Bifrost storage owner resolves.
    ///
    /// The same operator-facing type production reads from configuration, so a
    /// journey that declares a cache mode configures the production owner
    /// rather than labelling evidence.
    bifrost_storage_io: wyrd_server_bifrost::config::BifrostStorageIoConfig,
    /// Test-only request to panic the bound serve task after its drain returns.
    serve_task_panic_for_test: bool,
    /// Register the test-support MCP context probe in the `/mcp` tool catalog.
    mcp_context_probe: bool,
    /// `[kms]` configuration; `None` generates a file key, or inherits the
    /// running server's on a restart or replica.
    kms: Option<KmsConfig>,
    /// Lifetime guard of an inherited generated `[kms]` key directory.
    kms_dir: Option<Arc<TempDir>>,
    /// Hosted Verifier Deployment limits; `None` keeps the defaults with no
    /// prewarmed worker.
    verification_limits: Option<HostedLimits>,
    /// Queued runtime bounds; `None` keeps the production defaults. Boxed
    /// so the builder a journey holds across awaits stays small.
    verification_runtime_limits: Option<Box<RuntimeLimits>>,
    /// Hosted Verifier worker executable replacing the shipped same-profile
    /// `wyrd-server`, so a journey can prove a bad worker fails startup.
    verification_worker: Option<std::path::PathBuf>,
}

/// Test-only file paths for one replica's Bifrost peer identity and trust root.
///
/// The certificate is dual-EKU: the same paths back the private listener's
/// server identity and the client identity presented on outbound peer dials.
#[derive(Clone, Debug)]
pub struct TestBifrostPeerTls {
    /// Directory in the production `WYRD_PEER_TLS_DIR` layout holding the
    /// three files below as `ca.crt`, `tls.crt`, and `tls.key`.
    pub dir: std::path::PathBuf,
    /// Dual-EKU certificate chain PEM path.
    pub certificate_path: std::path::PathBuf,
    /// Private-key PEM path paired with the certificate chain.
    pub private_key_path: std::path::PathBuf,
    /// Peer CA certificate PEM path.
    pub ca_path: std::path::PathBuf,
    /// Certificate DNS identity every peer dial verifies.
    pub server_name: String,
}

impl TestBifrostPeerTls {
    /// Rebuilds the identity from a production-layout bundle directory.
    #[must_use]
    pub fn from_dir(dir: std::path::PathBuf) -> Self {
        Self {
            certificate_path: dir.join("tls.crt"),
            private_key_path: dir.join("tls.key"),
            ca_path: dir.join("ca.crt"),
            server_name: wyrd_server_foundation::PEER_SERVER_NAME.to_owned(),
            dir,
        }
    }

    /// Loads this identity into the production outbound peer TLS owner.
    ///
    /// The bundle is read by the production peer configuration loader over
    /// [`Self::dir`], so an incomplete or unreadable bundle fails composition
    /// exactly as it fails a deployed `wyrd-server` start.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdTestServerError::Start`] when the production loader
    /// refuses the bundle: `ca.crt`, `tls.crt`, or `tls.key` is unreadable,
    /// or the key is not PEM text.
    pub fn bifrost_peer_tls(
        &self,
    ) -> Result<bifrost_oracle::cluster::BifrostPeerTls, WyrdTestServerError> {
        let bundle = wyrd_server_bifrost::config::BifrostPeerConfig {
            tls_dir: Some(self.dir.clone()),
            ..wyrd_server_bifrost::config::BifrostPeerConfig::default()
        }
        .read_bundle()
        .map_err(WyrdTestServerError::Start)?
        .ok_or_else(|| {
            WyrdTestServerError::Start("peer TLS directory enables no peer bundle".to_owned())
        })?;
        Ok(bifrost_oracle::cluster::BifrostPeerTls::new(
            bundle.ca_certificate,
            self.server_name.clone(),
            bundle.certificate_chain,
            bundle.private_key,
        ))
    }
}

impl Default for WyrdTestServerBuilder {
    /// A builder with every test hook off.
    fn default() -> Self {
        Self {
            storage_settings: None,
            storage_handle: None,
            access_ttl: None,
            auth_verify_settings: None,
            trusted_issuer_configs: Vec::new(),
            workload_binding_configs: Vec::new(),
            mcp_registration_cards: Vec::new(),
            forge_interval: Duration::from_mins(1),
            wal_sync_delay: Duration::ZERO,
            scribe_admission: None,
            scribe_ingest_limits: IngestLimits::default(),
            scribe_outbox: ScribeOutboxSetup::default(),
            scribe_workers: ScribeWorkerOverrides::default(),
            effective_cpu_cap: None,
            scribe_geometry_for_test: None,
            scribe_persistence_faults_for_test: None,
            role_timing: None,
            node_id: None,
            bifrost_roles: [
                BifrostRuntimeRole::Scribe,
                BifrostRuntimeRole::ForgeCoordinator,
                BifrostRuntimeRole::ForgeWorker,
                BifrostRuntimeRole::Oracle,
            ]
            .into_iter()
            .collect(),
            bifrost_data_dir: None,
            bifrost_data_path: None,
            system_resources: None,
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes: None,
            oracle_runtime: None,
            telemetry: None,
            bind_addrs: None,
            github: None,
            billing: None,
            deletion: wyrd_server::config::DeletionConfig::default(),
            social: None,
            trusted_ingress: None,
            request_gate: None,
            public_url: None,
            server_tls: None,
            public_dispatch: None,
            self_collect_server_traces: false,
            platform_metrics: None,
            peer_tls: None,
            peer_tls_root: None,
            peer_bind: None,
            forge_process_role: ServerTarget::Combined,
            forge_completion_observer: None,
            forge_catalog: None,
            forge_config: None,
            readiness_failure: false,
            omit_token_verifier: false,
            limits: None,
            gateway_endpoints: None,
            provider_endpoints: None,
            gateway_vault_backend: None,
            gateway_price_catalog: None,
            stalled_drain_for_test: None,
            shutdown_drain_for_test: None,
            postgres_proxy_for_test: None,
            verification_runtime: false,
            bifrost_storage_io: wyrd_server_bifrost::config::BifrostStorageIoConfig::default(),
            serve_task_panic_for_test: false,
            mcp_context_probe: false,
            kms: None,
            kms_dir: None,
            verification_limits: None,
            verification_runtime_limits: None,
            verification_worker: None,
        }
    }
}

/// Result of a fixture-path principal bootstrap.
pub use crate::principal::Bootstrap;
/// Process memory a test holds until it drops.
pub use wyrd_server_verification::hosted::sandbox::OccupiedForTest;

/// The hosted limits a test server starts with: the defaults with no
/// prewarmed worker.
fn test_verification_limits() -> HostedLimits {
    HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    }
}

/// Write one random owner-only `file` key named `test` in a fresh directory
/// and return the `[kms]` configuration over it, as `wyrd init` writes one.
///
/// # Errors
/// Returns [`WyrdTestServerError::Start`] when the directory or file cannot
/// be created.
fn generated_kms() -> Result<(KmsConfig, Arc<TempDir>), WyrdTestServerError> {
    let start = |error: std::io::Error| WyrdTestServerError::Start(error.to_string());
    let dir = tempfile::tempdir().map_err(start)?;
    let mut key = [0_u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut key);
    let path = dir.path().join("test");
    std::fs::write(&path, base64::engine::general_purpose::STANDARD.encode(key)).map_err(start)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(start)?;
    let config = KmsConfig {
        backend: Some(KmsBackendKind::File),
        active_key: Some("test".to_owned()),
        key_dir: Some(dir.path().to_path_buf()),
        ..KmsConfig::default()
    };
    Ok((config, Arc::new(dir)))
}

/// Test server errors.
#[derive(Debug, Error)]
pub enum WyrdTestServerError {
    /// Server startup failed.
    #[error("test server failed to start: {0}")]
    Start(String),
    /// TCP listener bind failed.
    #[error("test server failed to bind: {0}")]
    Bind(String),
    /// A Scribe flush failed or did not settle within its bound.
    #[error("Scribe flush failed: {0}")]
    Flush(String),
    /// Serve task join failed.
    #[error("test server join failed: {0}")]
    Join(String),
    /// HTTP path returned an error status.
    #[error("HTTP error: status={status}, code={code}, body={body}")]
    Http {
        /// HTTP status.
        status: StatusCode,
        /// Stable Wyrd error code when present.
        code: String,
        /// Response body.
        body: String,
    },
    /// Auth flow failed.
    #[error("auth flow failed: {0}")]
    Auth(String),
    /// Audit query failed.
    #[error("audit query failed: {0}")]
    Audit(String),
    /// IO or request construction failed.
    #[error("io error: {0}")]
    Io(String),
    /// Surface is intentionally unsupported.
    #[error("not supported in this build: {0}")]
    Unsupported(String),
    /// SQL operation failed.
    #[error("sql error: {0}")]
    Sql(String),
    /// A Drift Verifier's baseline was not ready by the caller's deadline.
    #[error(
        "baseline of verifier {verifier} was not ready within {timeout:?}; last observed: {last:?}"
    )]
    BaselineNotReady {
        /// The Verifier Card whose baseline was awaited.
        verifier: CardUid,
        /// The deadline the caller allowed.
        timeout: Duration,
        /// The last baseline status read, `None` when the Verifier has no
        /// fitted baseline at all.
        last: Option<Box<DriftBaselineStatus>>,
    },
    /// The hosted memory queue did not reach the awaited length by the
    /// caller's deadline.
    #[error(
        "{expected} hosted operations never waited for memory within {timeout:?}; last observed: {last}"
    )]
    HostedWaitersNotReached {
        /// The awaited queue length.
        expected: usize,
        /// The deadline the caller allowed.
        timeout: Duration,
        /// The last queue length read.
        last: usize,
    },
}

impl From<WyrdTestServerError> for wyrd_spec::error::WyrdError {
    fn from(err: WyrdTestServerError) -> Self {
        let msg = err.to_string();
        match err {
            WyrdTestServerError::Start(_)
            | WyrdTestServerError::Flush(_)
            | WyrdTestServerError::Sql(_)
            | WyrdTestServerError::Http { .. }
            | WyrdTestServerError::Io(_)
            | WyrdTestServerError::Unsupported(_)
            | WyrdTestServerError::HostedWaitersNotReached { .. } => {
                wyrd_spec::error::WyrdError::HarnessStart {
                    message: msg,
                    details: serde_json::json!({}),
                }
            }
            WyrdTestServerError::Bind(_) | WyrdTestServerError::Join(_) => {
                wyrd_spec::error::WyrdError::HarnessBound {
                    message: msg,
                    details: serde_json::json!({}),
                }
            }
            WyrdTestServerError::Auth(_) | WyrdTestServerError::Audit(_) => {
                wyrd_spec::error::WyrdError::HarnessBootstrap {
                    message: msg,
                    details: serde_json::json!({}),
                }
            }
            WyrdTestServerError::BaselineNotReady { verifier, last, .. } => {
                wyrd_spec::error::WyrdError::VerificationBaselineNotReady {
                    message: msg,
                    details: serde_json::json!({
                        "verifier_card_uid": verifier,
                        "baseline": last,
                    }),
                }
            }
        }
    }
}

impl WyrdTestServer {
    /// Create a builder for customised startup.
    #[must_use]
    pub fn builder() -> WyrdTestServerBuilder {
        WyrdTestServerBuilder::default()
    }

    /// Start an in-process Wyrd server harness with default settings.
    ///
    /// # Errors
    /// Returns an error when database, storage, auth, or router state cannot be created.
    pub async fn start_in_process() -> Result<Self, WyrdTestServerError> {
        Box::pin(Self::builder().start_in_process()).await
    }

    /// Start a Wyrd server bound to a real OS-assigned TCP socket.
    ///
    /// # Errors
    /// Returns an error when startup or socket binding fails.
    pub async fn start_bound() -> Result<Self, WyrdTestServerError> {
        Box::pin(Self::builder().start_bound()).await
    }

    /// Shut down the server, settling its lifecycle owners before dropping fixtures.
    ///
    /// Runs [`Self::settle_lifecycle`] with the graceful [`TEARDOWN_BUDGET`],
    /// so every serve task and Bifrost role is drained or aborted and joined
    /// before the fixture database is released.
    ///
    /// A serve task that panicked is a real production defect, so its
    /// [`JoinError`](tokio::task::JoinError) is propagated rather than discarded: swallowing it lets a
    /// panic on a `tokio-runtime-worker` thread finish the run green, which is
    /// precisely the failure mode this seam exists to catch. A drain that
    /// exceeds the budget is aborted rather than reported — a slow drain is
    /// not the same signal as a panic.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Join`] when the serve task panicked or
    /// when the final blocking drop cannot be joined.
    pub async fn shutdown(mut self) -> Result<(), WyrdTestServerError> {
        let settled = self.settle_lifecycle(TEARDOWN_BUDGET).await;
        tokio::task::spawn_blocking(move || drop(self))
            .await
            .map_err(|error| WyrdTestServerError::Join(error.to_string()))?;
        settled
    }

    /// Drain or abort every owned database-using task before fixture release.
    ///
    /// The one teardown path for bound and in-process servers, used by
    /// [`Self::shutdown`], startup rollback, and [`Drop`]. It cancels the serve
    /// and state tokens, waits up to `budget` for a retained serve task, and
    /// aborts and joins that task when the budget expires so it is never
    /// detached. Unless a bound production serve task already returned its
    /// drain report, it then runs the existing [`Bifrost::shutdown`] (an
    /// in-process server first writes its Scribe outbox and records that no
    /// supervised Forge task exists, as the bound serve task would) against a
    /// `budget` deadline, whose failure path aborts every selected role, and
    /// falls back to [`Bifrost::abort`] when that shutdown does not finish in
    /// time, then shuts the verification submission outbox down and joins its
    /// writer, as the serve task does. A zero `budget` skips the graceful Bifrost drain and aborts
    /// directly. The abort is awaited to completion without a deadline: it is
    /// the fence that guarantees no governed storage request or retained
    /// loader is still live, so the owner is marked settled only after a clean
    /// drain or a completed abort. Repeated calls are no-ops once both owners
    /// have settled, and a call cancelled mid-abort leaves the owner unsettled
    /// so the next call repeats the idempotent abort.
    ///
    /// [`Bifrost::shutdown`]: wyrd_server_bifrost::Bifrost::shutdown
    /// [`Bifrost::abort`]: wyrd_server_bifrost::Bifrost::abort
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Join`] when the serve task panicked. The
    /// Bifrost owner is still settled first, so the fixture can be released.
    async fn settle_lifecycle(&mut self, budget: Duration) -> Result<(), WyrdTestServerError> {
        if let Some(token) = self.shutdown_token.take() {
            token.cancel();
        }
        // An in-process server holds no serve token, but its composed Oracle
        // and Scribe roles still watch the state token.
        self.inner.state.shutdown_token.cancel();
        let mut outcome = Ok(());
        if let Some(mut handle) = self.serve_handle.take() {
            if let Ok(join) = tokio::time::timeout(budget, &mut handle).await {
                match serve_task_outcome(join) {
                    Ok(Ok(_report)) => {
                        self.bifrost_settled |= matches!(self.mode, Mode::Bound { .. });
                    }
                    Ok(Err(exit)) => {
                        tracing::warn!(?exit, "bound serve task exited terminally during shutdown");
                    }
                    Err(error) => outcome = Err(error),
                }
            } else {
                tracing::warn!("serve task did not drain within the teardown budget; aborting");
                handle.abort();
                if let Err(error) = handle.await
                    && error.is_panic()
                {
                    outcome = Err(WyrdTestServerError::Join(format!(
                        "bound serve task: {error}"
                    )));
                }
            }
        }
        let deadline = tokio::time::Instant::now() + budget;
        if !self.bifrost_settled {
            let bifrost = &self.inner.state.bifrost;
            if matches!(self.mode, Mode::InProcess) && !budget.is_zero() {
                // No serve task runs this drain, so follow its order here:
                // write the Scribe outbox while Scribe still accepts, then
                // drain Bifrost with no supervised Forge task to join.
                self.inner
                    .state
                    .bifrost
                    .scribe_outbox()
                    .shutdown(deadline.into_std())
                    .await;
                let closed = self.inner.state.storage_producer.close();
                if !matches!(tokio::time::timeout_at(deadline, closed).await, Ok(Ok(()))) {
                    tracing::warn!("storage producer did not close");
                }
                bifrost.mark_unsupervised_for_test();
            }
            let drained = !budget.is_zero()
                && matches!(
                    tokio::time::timeout_at(deadline, bifrost.shutdown(deadline.into_std())).await,
                    Ok(Ok(_))
                );
            if !drained {
                tracing::warn!("Bifrost did not drain within the teardown budget; awaiting abort");
                bifrost.abort();
            }
            // As the serve task does: queue what the submission outbox holds,
            // then join its writer, whose sink holds the Scribe outbox.
            self.inner
                .state
                .verification
                .submissions()
                .shutdown(deadline.into_std())
                .await;
            self.bifrost_settled = true;
        }
        if !budget.is_zero() {
            let _ = tokio::time::timeout_at(deadline, self.inner.state.postgres.close()).await;
        }
        outcome
    }

    /// Shut this server down, then boot `builder` as a fresh bound server over
    /// the same Postgres fixture and artifact storage.
    ///
    /// This is what a process restart looks like to durable state: every
    /// committed row — principals, API keys, role grants, gateway
    /// configuration, and sealed managed-secret envelopes — survives, while
    /// in-memory state, the token-signing key, and sockets are rebuilt. The
    /// fixture and storage are retained across the shutdown so dropping the
    /// old server does not release the database. The Bifrost data root is a
    /// pod's volume: unless `builder` mounts another, the replacement reopens
    /// the same directory, after shutdown released the old owner's lock, so
    /// acknowledged data still in its WAL or staged files, and its volume
    /// identity, survive even a shutdown that aborted at its budget.
    /// Previously minted access tokens are signed by the old process's key, so
    /// callers exchange their API keys again against the restarted server.
    ///
    /// # Errors
    /// Returns an error when the old server fails to shut down or the
    /// replacement fails to start or bind.
    pub async fn restart_bound(
        self,
        builder: WyrdTestServerBuilder,
    ) -> Result<WyrdTestServer, WyrdTestServerError> {
        let stopped = Box::pin(self.stop_for_test(builder)).await?;
        Box::pin(stopped.start_bound()).await
    }

    /// Shut this server down and keep what `builder` needs to serve the same
    /// deployment again, so a journey can back up or replace its durable state
    /// while nothing runs over it. [`Self::restart_bound`] describes what
    /// survives.
    ///
    /// # Errors
    /// Returns an error when the server fails to shut down.
    pub async fn stop_for_test(
        self,
        mut builder: WyrdTestServerBuilder,
    ) -> Result<StoppedServer, WyrdTestServerError> {
        let fixture = Arc::clone(&self.inner.fixture);
        let storage = Arc::clone(&self.inner.state.storage);
        let storage_root = self.inner.storage_root.clone();
        let data_dir = Arc::clone(&self.inner.bifrost_data_dir);
        let data_path = self.inner.bifrost_data_path.clone();
        self.inherit_deployment(&mut builder);
        self.shutdown().await?;
        builder.bifrost_data_dir.get_or_insert(data_dir);
        builder.bifrost_data_path.get_or_insert(data_path);
        Ok(StoppedServer {
            builder,
            fixture,
            storage,
            storage_root,
        })
    }

    /// Start `builder` as a second in-process replica over this server's
    /// Postgres fixture and artifact storage, leaving this server running.
    ///
    /// The replica builds its own application state, auth handles, and
    /// `[kms]` facade from `builder` (this server's `[kms]` unless it names
    /// another), so a journey can prove that durable state written through
    /// one replica is served by another without a restart, and that replicas
    /// holding different key sets interoperate during rotation. Like
    /// [`Self::start_in_process`], it runs the current-authority propagation
    /// worker.
    ///
    /// # Errors
    /// Returns an error when the replica fails to start.
    pub async fn start_replica(
        &self,
        mut builder: WyrdTestServerBuilder,
    ) -> Result<WyrdTestServer, WyrdTestServerError> {
        self.inherit_deployment(&mut builder);
        let fixture = Arc::clone(&self.inner.fixture);
        let storage = Arc::clone(&self.inner.state.storage);
        let storage_root = self.inner.storage_root.clone();
        let replica =
            on_shared_runtime(move || builder.start_with_resources(fixture, storage, storage_root))
                .await?;
        replica.propagate_authority();
        Ok(replica)
    }

    /// Start the current-authority propagation and workspace-directory
    /// workers of an unbound server, leaving its other workers for
    /// [`Self::bind`].
    ///
    /// Current authority and the discovery directory reach an unbound
    /// server as they reach a bound one, so a test observes access and
    /// contact changes committed through any replica within their
    /// propagation bound. Idempotent: each worker leaves the pending set when
    /// it starts.
    fn propagate_authority(&self) {
        let started: Vec<_> = {
            let mut workers = self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (projections, rest) =
                std::mem::take(&mut *workers)
                    .into_iter()
                    .partition(|(name, _)| {
                        matches!(*name, "authorization_cache" | "workspace_directory")
                    });
            *workers = rest;
            projections
        };
        for (_, worker) in started {
            wyrd_runtime::runtime().spawn(worker);
        }
    }

    /// Start `builder` as a second replica like
    /// [`start_replica`](Self::start_replica), then bind it to loopback
    /// sockets so out-of-process clients reach it over HTTP.
    ///
    /// # Errors
    /// Returns an error when the replica fails to start or bind.
    pub async fn start_bound_replica(
        &self,
        mut builder: WyrdTestServerBuilder,
    ) -> Result<WyrdTestServer, WyrdTestServerError> {
        self.inherit_deployment(&mut builder);
        if builder.bind_addrs.is_none() {
            builder.bind_addrs = Some((reserve_loopback_addr()?, reserve_loopback_addr()?));
        }
        let fixture = Arc::clone(&self.inner.fixture);
        let storage = Arc::clone(&self.inner.state.storage);
        let storage_root = self.inner.storage_root.clone();
        on_shared_runtime(move || async move {
            let server =
                Box::pin(builder.start_with_resources(fixture, storage, storage_root)).await?;
            Box::pin(server.bind()).await
        })
        .await
    }

    /// Cancel the serve task, join it in place, and return its drain outcome.
    ///
    /// Unlike [`shutdown`](Self::shutdown) and
    /// [`shutdown_and_inspect`](Self::shutdown_and_inspect) this seam borrows
    /// `self` instead of consuming it, so the caller keeps the harness — and
    /// therefore the last [`AppState`] — alive past the join. That is what makes
    /// production teardown reproducible from a test: once the serve task has
    /// dropped its own `AppState` clone, the caller's frame owns the final
    /// reference and drops it wherever the test chooses, rather than inside the
    /// `spawn_blocking` that `shutdown` uses.
    ///
    /// The returned [`BifrostShutdownReport`] is the report `BoundServer::run`
    /// produced from the real production drain, not a test-invoked second
    /// shutdown.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when no bound serve task is
    /// running or when the server exited terminally, and
    /// [`WyrdTestServerError::Join`] when the serve task panicked or the join
    /// exceeded its bounded budget.
    pub async fn cancel_and_join_for_test(
        &mut self,
    ) -> Result<BifrostShutdownReport, WyrdTestServerError> {
        if let Some(token) = self.shutdown_token.take() {
            token.cancel();
        }
        let handle = self.serve_handle.take().ok_or_else(|| {
            WyrdTestServerError::Start(
                "in-place teardown requires a running bound server".to_owned(),
            )
        })?;
        let join = tokio::time::timeout(Duration::from_secs(70), handle)
            .await
            .map_err(|_| {
                WyrdTestServerError::Join("serve task did not join before its deadline".to_owned())
            })?;
        let report = serve_task_outcome(join)?.map_err(|exit| {
            WyrdTestServerError::Start(format!("server exited terminally: {exit:?}"))
        })?;
        self.bifrost_settled |= matches!(self.mode, Mode::Bound { .. });
        Ok(report)
    }

    /// Abruptly terminate the test server without running graceful Scribe drain.
    ///
    /// This test-tier seam aborts the bound supervisor and the Bifrost roles after
    /// cancellation and then drops the server, leaving configured WAL and storage
    /// roots owned by the caller's cluster fixture for replay assertions.
    ///
    /// # Errors
    ///
    /// Returns an error only when the supervisor join reports a panic. Normal
    /// task cancellation is treated as the expected abrupt termination path.
    pub async fn terminate_abruptly_for_test(mut self) -> Result<(), WyrdTestServerError> {
        if let Some(token) = self.shutdown_token.take() {
            token.cancel();
        }
        if let Some(handle) = self.serve_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        // A zero budget aborts the Bifrost roles without a graceful drain, so
        // nothing of this server outlives the abrupt stop.
        let _ = self.settle_lifecycle(Duration::ZERO).await;
        Ok(())
    }

    /// Await a bound production supervisor that must fail terminally.
    ///
    /// The method does not initiate shutdown. It consumes the server only after
    /// `WyrdServer::run` has observed a terminal subsystem failure, removed
    /// readiness, cancelled sibling work, and completed its bounded drain.
    ///
    /// # Errors
    ///
    /// Returns an error on timeout, task-join failure, or an unexpected clean
    /// server exit. The returned string is the production terminal exit.
    pub async fn await_terminal_failure_for_test(
        mut self,
        deadline: Duration,
    ) -> Result<String, WyrdTestServerError> {
        let handle = self.serve_handle.take().ok_or_else(|| {
            WyrdTestServerError::Start(
                "terminal-failure wait requires a running bound server".to_owned(),
            )
        })?;
        let result = tokio::time::timeout(deadline, handle)
            .await
            .map_err(|_| {
                WyrdTestServerError::Start(
                    "production supervisor did not fail within the bounded drain deadline"
                        .to_owned(),
                )
            })?
            .map_err(|error| WyrdTestServerError::Join(error.to_string()))?;
        let terminal = match result {
            Ok(_report) => Err(WyrdTestServerError::Start(
                "production supervisor exited cleanly while terminal failure was required"
                    .to_owned(),
            )),
            Err(exit) => Ok(format!("{exit:?}")),
        };
        // The production drain already ran its abort path; repeat that abort
        // without a graceful budget before releasing the fixture.
        let _ = self.settle_lifecycle(Duration::ZERO).await;
        tokio::task::spawn_blocking(move || drop(self))
            .await
            .map_err(|error| WyrdTestServerError::Join(error.to_string()))?;
        terminal
    }

    /// Shut down the bound workers and return concrete owner lifecycle evidence.
    ///
    /// Cancels the server shutdown token, then joins the serve task before any
    /// Scribe seal runs. The load-bearing invariant is that no Scribe seal or
    /// flush may run while the forge worker is still live: `token.cancel()` only
    /// signals the worker, which remains live inside its claim loop until it is
    /// joined. In `Mode::Bound`, joining `serve_handle` runs `WyrdServer::run`'s
    /// production drain-then-seal to completion, so the join is the point at
    /// which worker liveness ends. Sealing before that join would let the live
    /// worker claim a freshly sealed generation it cannot finish, stranding a
    /// non-terminal Forge claim. The join timeout therefore covers the real
    /// drain-and-seal budget, not a pre-drained join. The explicit
    /// [`ScribeImpl::shutdown`] afterward is the idempotent path for non-Bound
    /// harness modes that never ran `bound.run()`; after the join the worker is
    /// quiesced, so it drains a stable pipeline.
    ///
    /// # Errors
    /// Returns an error if the serve task join times out or the final Scribe
    /// inspection cannot be read.
    pub async fn shutdown_and_inspect(
        mut self,
    ) -> Result<ServerShutdownInspection, WyrdTestServerError> {
        if let Some(token) = self.shutdown_token.take() {
            token.cancel();
        }
        let listeners_stopped = if let Some(handle) = self.serve_handle.take() {
            tokio::time::timeout(Duration::from_secs(70), handle)
                .await
                .map_err(|_| WyrdTestServerError::Start("server shutdown timed out".to_owned()))?
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?
                .map_err(|error| WyrdTestServerError::Start(format!("server exited: {error:?}")))?;
            true
        } else {
            !matches!(self.mode, Mode::Bound { .. })
        };
        let scribe = self
            .inner
            .state
            .bifrost_scribe_for_test()
            .map(|_| self.scribe_inspection_snapshot())
            .transpose()?;
        let scribe_inflight = self
            .bifrost_scribe()
            .map_or(0, |scribe| scribe.inflight_items_for_test() as u64);
        let inspection = ServerShutdownInspection {
            scribe,
            scribe_inflight,
            listeners_stopped,
            supervised_tasks: self.supervised_task_count_for_test() as u64,
        };
        if listeners_stopped {
            self.bifrost_settled |= matches!(self.mode, Mode::Bound { .. });
        }
        self.settle_lifecycle(TEARDOWN_BUDGET).await?;
        tokio::task::spawn_blocking(move || drop(self))
            .await
            .map_err(|error| WyrdTestServerError::Join(error.to_string()))?;
        Ok(inspection)
    }

    /// Cancel bound server workers without dropping the server-owned fixtures.
    ///
    /// Gated journeys use this to verify worker cleanup and then inspect or
    /// drain durable state before [`Self::shutdown`] releases the test database.
    pub fn cancel_bound_workers(&self) {
        if let Some(token) = &self.shutdown_token {
            token.cancel();
        }
    }

    /// Return the number of bound supervisor tasks still owned by this server.
    #[must_use]
    pub fn supervised_task_count_for_test(&self) -> usize {
        usize::from(self.serve_handle.is_some())
    }

    /// Stage one server span write for `tenant` on the process Scribe outbox,
    /// the write the server's tenant span sink and its platform diagnostic
    /// writer stage, carrying a caller-chosen span.
    ///
    /// A journey uses it to place spans at instants the server's own clock
    /// cannot produce, such as diagnostics older than their retention, and
    /// then reads them back through the production Scribe, Forge and query
    /// paths. The write is delivered in the background like every staged
    /// write; [`Self::settle_bifrost_outbox`] waits for it.
    ///
    /// # Panics
    /// Never in practice: the write's permit comes from a fresh one-permit
    /// semaphore.
    pub fn stage_server_spans_for_test(
        &self,
        tenant: DataTenantId,
        spans: wyrd_tonic::otlp::trace::v1::ResourceSpans,
    ) {
        let permit = std::sync::Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .expect("a fresh semaphore grants its only permit");
        self.inner.state.bifrost.scribe_outbox().stage(
            tenant,
            wyrd_server_outbox::scribe_outbox::ScribeWrite::ServerSpans {
                attribution: Attribution::unresolved(),
                spans: Box::new(spans),
                permit,
            },
        );
    }

    /// Wait until every write staged on the server's Scribe outbox has reached Scribe.
    ///
    /// Audit decisions, gateway captures, and Verifier results are staged on
    /// the outbox and written to Scribe in the background. After this returns,
    /// the writes staged before the call are in Scribe's memtable and
    /// queryable, and nothing has been sealed or published, so a journey can
    /// query rows that are still live. Every queued execution whose input
    /// Scribe acknowledged is then admitted into the queue, and every one that
    /// already ended is published when this server runs the verification
    /// runtime, which is what publishes them.
    ///
    /// # Errors
    /// Returns an error when staged writes do not reach Scribe, acknowledged
    /// executions are not admitted, or ended ones are not published, within
    /// the bound, or the queue cannot be read.
    pub async fn settle_bifrost_outbox(&self) -> Result<(), WyrdTestServerError> {
        let deadline = std::time::Instant::now() + FLUSH_BIFROST_BOUND;
        let unwritten = self
            .inner
            .state
            .bifrost
            .scribe_outbox()
            .settle(deadline)
            .await;
        if unwritten != 0 {
            return Err(WyrdTestServerError::Flush(format!(
                "{unwritten} staged Scribe writes did not settle within {FLUSH_BIFROST_BOUND:?}"
            )));
        }
        let unadmitted = self
            .inner
            .state
            .verification
            .submissions()
            .settle(deadline)
            .await;
        if unadmitted != 0 {
            return Err(WyrdTestServerError::Flush(format!(
                "{unadmitted} acknowledged executions were not admitted within {FLUSH_BIFROST_BOUND:?}"
            )));
        }
        if self.inner.verification_runtime && self.serve_handle.is_some() {
            self.await_executions_published().await?;
        }
        Ok(())
    }

    /// Wait until every execution that has ended by now is published. A
    /// journey driving its own verification runtime calls this before stopping
    /// it, since a stopped runtime leaves the rest to the next one.
    ///
    /// # Errors
    /// Returns an error when one is still unpublished within the flush bound,
    /// or the queue cannot be read.
    pub async fn await_executions_published(&self) -> Result<(), WyrdTestServerError> {
        let deadline = std::time::Instant::now() + FLUSH_BIFROST_BOUND;
        let failed = |error: &dyn std::fmt::Display| WyrdTestServerError::Flush(error.to_string());
        let pool = self
            .inner
            .fixture
            .superuser_pool()
            .map_err(|error| failed(&error))?;
        let mut ended: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verification_queue \
             WHERE publication_pending \
             AND status IN ('completed', 'cancelled', 'timed_out', 'errored')",
        )
        .fetch_all(&pool)
        .await
        .map_err(|error| failed(&error))?;
        while !ended.is_empty() {
            if std::time::Instant::now() >= deadline {
                return Err(WyrdTestServerError::Flush(format!(
                    "{} ended executions were not published within {FLUSH_BIFROST_BOUND:?}",
                    ended.len()
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            ended = sqlx::query_scalar(
                "SELECT execution_id FROM wyrd.verification_queue \
                 WHERE publication_pending AND execution_id = ANY($1)",
            )
            .bind(&ended)
            .fetch_all(&pool)
            .await
            .map_err(|error| failed(&error))?;
        }
        Ok(())
    }

    /// Flush the server-owned Scribe through its staged and claim lifecycle.
    ///
    /// The server's Scribe outbox settles first, so audit decisions, gateway
    /// captures, and the executions that ended before the call reach Scribe
    /// before it flushes. This is intentionally test-tier only: production
    /// callers use the generation and shutdown coordinators rather than
    /// reaching into Scribe. The flush itself is the production path, so what
    /// a journey observes afterwards is what a real pod publishes.
    ///
    /// # Errors
    /// Returns an error when staged writes do not reach Scribe or the flush
    /// does not settle within the bound, the server has no Scribe, or a
    /// residue claim cannot publish.
    pub async fn flush_bifrost(&self) -> Result<(), WyrdTestServerError> {
        self.settle_bifrost_outbox().await?;
        tokio::time::timeout(
            FLUSH_BIFROST_BOUND,
            self.inner.state.flush_scribe_for_test(),
        )
        .await
        .map_err(|_| {
            WyrdTestServerError::Flush(format!(
                "staged rows did not settle within {FLUSH_BIFROST_BOUND:?}"
            ))
        })?
        .map_err(|error| WyrdTestServerError::Flush(error.to_string()))
    }

    /// Publish every accepted row, then record and publish its usage, so a
    /// following usage read reports it.
    ///
    /// Flushes accepted rows (which directly emits `usage_hourly` on
    /// publication), runs [`Self::meter_storage`], flushes the emitted usage/storage rows to published visibility, and then
    /// syncs ingress budget totals and the Scribe watermark past those rows.
    ///
    /// # Errors
    /// Returns flush or sync errors when the pod has no operator pool or
    /// publication fails.
    pub async fn project_usage(&self) -> Result<(), WyrdTestServerError> {
        self.flush_bifrost().await?;
        self.meter_storage().await?;
        let operator = self.operator_pool();
        self.flush_bifrost().await?;
        let local_scribe = self
            .inner
            .state
            .bifrost
            .scribe()
            .map(|s| (s.node_id(), std::sync::Arc::clone(s.scribe_impl())));
        let scribe_ref = local_scribe.as_ref().map(|(id, s)| (*id, s));
        self.inner
            .state
            .tenant_policies
            .ingress_budget()
            .sync_once(&operator, Some(&operator), scribe_ref)
            .await
            .map_err(WyrdTestServerError::Flush)
    }

    /// Report this pod's storage coverage, then run one [`StorageReconciler`]
    /// pass over every tenant into `bifrost.system.storage_hourly` and
    /// `wyrd.tenant_storage_summary`, as the pod's hourly worker does.
    /// Returns how many tenants the pass reconciled.
    ///
    /// # Errors
    /// Returns the coverage report's SQL error.
    ///
    /// [`StorageReconciler`]: wyrd_server_registry::storage::reconciler::StorageReconciler
    pub async fn meter_storage(&self) -> Result<usize, WyrdTestServerError> {
        self.inner
            .state
            .storage_producer
            .report()
            .await
            .map_err(|error| WyrdTestServerError::Flush(error.to_string()))?;
        Ok(
            wyrd_server_registry::storage::reconciler::StorageReconciler::new(
                self.inner.state.registry().clone(),
                self.operator_pool(),
            )
            .tick()
            .await,
        )
    }

    /// Freeze every writable generation into an immutable staged member.
    ///
    /// This is the first half of the durable lifecycle taken on its own.
    /// [`flush_bifrost`](Self::flush_bifrost) performs the freeze and the
    /// publication together, so a caller that only uses it can never observe
    /// the state between them. Sealing separately is what makes the
    /// active-to-staged boundary a real transition a workload can checkpoint
    /// rather than a name with nothing behind it.
    ///
    /// The seal is pod-wide, matching the shard owner it drives: there is no
    /// per-tenant freeze.
    ///
    /// # Errors
    ///
    /// Returns an error when the server owns no Scribe, or when a shard cannot
    /// freeze its writable generations. A shard that did not freeze leaves its
    /// rows appendable and WAL-authoritative, so the caller may retry.
    pub async fn seal_bifrost_writable_for_test(&self) -> Result<(), WyrdTestServerError> {
        self.bifrost_scribe()
            .ok_or_else(|| WyrdTestServerError::Start("server owns no Scribe".to_owned()))?
            .flush_writable_for_test()
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Freeze every writable generation and wait until each is a staged run.
    ///
    /// Unlike [`seal_bifrost_writable_for_test`](Self::seal_bifrost_writable_for_test),
    /// which returns once the freeze is queued, this returns once the frozen
    /// rows are durable staged runs, and nothing has published them. It is the
    /// first half of [`flush_bifrost`](Self::flush_bifrost), so a journey can
    /// query rows that staged runs serve.
    ///
    /// # Errors
    ///
    /// Returns an error when the server owns no Scribe, or when a shard cannot
    /// freeze its writable generations.
    pub async fn stage_bifrost_writable_for_test(&self) -> Result<(), WyrdTestServerError> {
        self.bifrost_scribe()
            .ok_or_else(|| WyrdTestServerError::Start("server owns no Scribe".to_owned()))?
            .stage_writable()
            .await
            .map(|_| ())
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Publish only the staged residue belonging to one physical partition.
    ///
    /// [`flush_bifrost`](Self::flush_bifrost) settles every ready key at once,
    /// so a caller that only uses it can never observe a pod in which one
    /// partition is served by a published hot object while a neighbouring
    /// partition is still served by its live authority. That mixed state is an
    /// ordinary production state, and it is the state a pinned cut has to read
    /// correctly. This drives the same production residue and fenced
    /// publication owner for the already-staged keys of one partition.
    ///
    /// Returns how many claims published.
    ///
    /// # Errors
    ///
    /// Returns an error when the server owns no Scribe, or when the selected
    /// key's residue claim or its fenced publication is refused. The remaining
    /// keys stay staged and their WAL stays authoritative.
    pub async fn publish_bifrost_partition_for_test(
        &self,
        partition: bifrost_oracle::catalog::TimePartition,
    ) -> Result<usize, WyrdTestServerError> {
        self.bifrost_scribe()
            .ok_or_else(|| WyrdTestServerError::Start("server owns no Scribe".to_owned()))?
            .publish_partition_for_test(partition)
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Report where every generation this pod still tracks is readable.
    ///
    /// The hot-source registry is the pod's single answer to that question, so
    /// a case proving one partition is hot-published while another is still
    /// live reads the authority itself rather than inferring it.
    ///
    /// # Errors
    ///
    /// Returns an error when the server owns no Scribe or the registry lock is
    /// poisoned.
    pub fn bifrost_live_authorities_for_test(
        &self,
    ) -> Result<Vec<bifrost_oracle::scribe::hot_source::LiveAuthority>, WyrdTestServerError> {
        self.bifrost_scribe()
            .ok_or_else(|| WyrdTestServerError::Start("server owns no Scribe".to_owned()))?
            .live_authorities_for_test()
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Seed deterministic rows through the public gRPC ingest and Scribe flush paths.
    ///
    /// # Errors
    ///
    /// Returns an error when the service credential, Arrow IPC encoding, gRPC
    /// ingest, or durable flush cannot complete.
    pub async fn seed_bifrost_rows(
        &self,
        table: &str,
        rows: &[i64],
    ) -> Result<Vec<i64>, WyrdTestServerError> {
        self.seed_bifrost_rows_for_tenant(self.data_tenant_id(), table, rows)
            .await
    }

    /// Seed deterministic rows through public ingest for one explicit tenant.
    ///
    /// This helper creates the writer after the server is already ready, then
    /// uses the normal API-key exchange, public gRPC ingest, and tenant-bound
    /// Scribe flush paths. It is the production-shaped late-tenant write seam.
    ///
    /// # Errors
    ///
    /// Returns an error when tenant-scoped credential creation, Arrow IPC
    /// encoding, public ingest, or the tenant-bound durable flush fails.
    pub async fn seed_bifrost_rows_for_tenant(
        &self,
        tenant_id: DataTenantId,
        table: &str,
        rows: &[i64],
    ) -> Result<Vec<i64>, WyrdTestServerError> {
        let bootstrap = self
            .bootstrap_service_in_tenant(
                tenant_id,
                &format!("bifrost-seed-{}", Uuid::now_v7().simple()),
                &["admin"],
            )
            .await?;
        let api_key = bootstrap
            .api_key()
            .ok_or_else(|| WyrdTestServerError::Auth("seed requires a service key".to_owned()))?
            .clone();
        let schema = std::sync::Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let writer = crate::bifrost::write::BifrostWriter::connect(
            ClientConfig {
                grpc: GrpcConfig {
                    endpoint: self
                        .grpc_url()
                        .ok_or_else(|| WyrdTestServerError::Start("missing gRPC URL".to_owned()))?,
                    connect_retries: 0,
                    ..GrpcConfig::default()
                },
                http: HttpConfig {
                    base_url: self
                        .base_url()
                        .ok_or_else(|| WyrdTestServerError::Start("missing HTTP URL".to_owned()))?
                        .to_owned(),
                    ..HttpConfig::default()
                },
                credential: Some(api_key),
                ..ClientConfig::default()
            },
            bootstrap
                .card_ref()
                .ok_or_else(|| {
                    WyrdTestServerError::Auth("seed requires a machine principal".to_owned())
                })?
                .clone(),
        )
        .await
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        writer
            .write(
                table,
                &schema,
                rows.iter()
                    .map(|value| format!(r#"{{"value": {value}}}"#).into_bytes()),
            )
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        self.flush_bifrost().await?;
        Ok(rows.to_vec())
    }

    /// Mint an authenticated token that intentionally lacks query-read permission.
    ///
    /// # Errors
    ///
    /// Returns an authentication error when the role-less service cannot be
    /// bootstrapped or its API key cannot be exchanged.
    pub async fn query_denied_token(&self) -> Result<String, WyrdTestServerError> {
        let bootstrap = self
            .bootstrap_service(&format!("bifrost-denied-{}", Uuid::now_v7().simple()), &[])
            .await?;
        let api_key = bootstrap.api_key().ok_or_else(|| {
            WyrdTestServerError::Auth("denied token requires a service key".to_owned())
        })?;
        self.exchange_api_key(api_key).await
    }

    /// Schedule EOF for the next query after its schema frame.
    pub fn fail_next_query_after_schema(&self) {
        self.inner
            .state
            .bifrost
            .query_stream_fault()
            .set_next(QueryStreamFault::EofAfterSchema);
    }

    /// Schedule EOF for the next query after its first batch frame.
    pub fn fail_next_query_after_batch(&self) {
        self.inner
            .state
            .bifrost
            .query_stream_fault()
            .set_next(QueryStreamFault::EofAfterBatch);
    }

    /// End every query after its first batch frame until called with `false`.
    pub fn fail_queries_after_batch(&self, failing: bool) {
        self.inner
            .state
            .bifrost
            .query_stream_fault()
            .set_every(failing.then_some(QueryStreamFault::EofAfterBatch));
    }

    /// Show a reader some rows are hidden from the operators of its plans and
    /// profiles, or withhold them again as production does, so a test can see
    /// what a scoped read opens.
    ///
    /// # Errors
    /// Returns an error when this server composes no Oracle.
    pub fn reveal_restricted_operators(&self, reveal: bool) -> Result<(), WyrdTestServerError> {
        self.inner
            .state
            .bifrost_query()
            .ok_or_else(|| WyrdTestServerError::Io("server composes no Oracle".to_owned()))?
            .engine()
            .reveal_restricted_operators_for_test(reveal);
        Ok(())
    }

    /// Lose the next executed profile's query-history recording while the
    /// query and its terminal profile complete unchanged.
    ///
    /// # Errors
    /// Returns an error when this server composes no Oracle.
    pub fn lose_next_query_profile_recording(&self) -> Result<(), WyrdTestServerError> {
        self.inner
            .state
            .bifrost_query()
            .ok_or_else(|| WyrdTestServerError::Io("server composes no Oracle".to_owned()))?
            .engine()
            .lose_next_profile_recording_for_test();
        Ok(())
    }

    /// Bound this server's query-history visibility to `retention` instead
    /// of the configured whole days, so a journey can observe expiry.
    pub fn set_query_profile_retention_for_test(&self, retention: Duration) {
        self.inner
            .state
            .bifrost
            .query_stream_fault()
            .set_profile_retention(retention);
    }

    /// Stall the next query after its schema frame using test-tier notifications.
    pub fn stall_next_query_after_schema(&self) {
        let stall = self
            .inner
            .state
            .bifrost
            .query_stream_fault()
            .stall_next_after_schema();
        if let Ok(mut stalls) = self.inner.query_stream_stall.lock() {
            stalls.push(stall);
        }
    }

    /// Arms the next admitted Oracle query to hold `bytes` of governed memory.
    ///
    /// Forwards to the controller `OracleResources` owns beside its shared
    /// root; the reservation is grown through the admitted query's own view, so
    /// the occupancy a journey observes is real governed memory rather than a
    /// harness counter.
    ///
    /// # Errors
    ///
    /// Returns a start error when this server does not host an Oracle role.
    pub fn hold_next_query_memory(&self, bytes: usize) -> Result<(), WyrdTestServerError> {
        self.oracle_memory_hold()?.arm(bytes);
        Ok(())
    }

    /// Waits until an admitted query is holding the armed reservation.
    ///
    /// # Errors
    ///
    /// Returns a start error when this server does not host an Oracle role, or
    /// when no query engages the hold before the server drain deadline.
    pub async fn wait_query_memory_hold(&self) -> Result<(), WyrdTestServerError> {
        let hold = self.oracle_memory_hold()?;
        let deadline = Duration::from_millis(WyrdServerConfig::default().shutdown.drain_ms);
        tokio::time::timeout(deadline, hold.wait_engaged())
            .await
            .map_err(|_| {
                WyrdTestServerError::Start("query memory hold deadline elapsed".to_owned())
            })
    }

    /// Arms the next admitted Oracle query to park after its first batch frame.
    ///
    /// Forwards to the controller `OracleResources` owns; the returned park
    /// reports when the query has streamed rows and parked, and resolves it to
    /// resume or to fail through a real refused growth of its own pool.
    ///
    /// # Errors
    ///
    /// Returns a start error when this server does not host an Oracle role.
    pub fn park_next_query_after_rows(
        &self,
    ) -> Result<Arc<bifrost_oracle::resources::OracleQueryPark>, WyrdTestServerError> {
        Ok(self.oracle_memory_hold()?.park_next_after_rows())
    }

    /// Releases the retained reservation back to the shared Oracle root.
    ///
    /// # Errors
    ///
    /// Returns a start error when this server does not host an Oracle role.
    pub fn release_query_memory_hold(&self) -> Result<(), WyrdTestServerError> {
        self.oracle_memory_hold()?.release();
        Ok(())
    }

    /// Borrows this server's Oracle memory-hold controller.
    ///
    /// # Errors
    ///
    /// Returns a start error when this server composed no Oracle capability.
    fn oracle_memory_hold(
        &self,
    ) -> Result<Arc<bifrost_oracle::resources::OracleQueryMemoryHold>, WyrdTestServerError> {
        Ok(self
            .inner
            .state
            .bifrost_resources()
            .and_then(bifrost_oracle::resources::BifrostRoleResources::oracle)
            .ok_or_else(|| WyrdTestServerError::Start("Oracle role is not hosted".to_owned()))?
            .memory_hold())
    }

    /// Arms one passive capture of the next query's resource probe.
    ///
    /// The returned observer is the caller's to hold and await; unlike the
    /// schema stall, nothing here owns, truncates, stalls, or cancels the
    /// stream, so the query still drains entirely through its real public
    /// client. Only the arm operation is delegated, so no harness slot retains
    /// the capture.
    #[must_use]
    pub fn capture_next_query_resource_probe(
        &self,
    ) -> Arc<wyrd_server_bifrost::QueryStreamProbeCapture> {
        self.inner
            .state
            .bifrost
            .query_stream_fault()
            .capture_next_probe()
    }

    /// Wait until the scheduled query reaches its schema stall.
    ///
    /// # Errors
    ///
    /// Returns a lifecycle error when no stall is scheduled or the server drain
    /// deadline expires before the response reaches its deterministic barrier.
    pub async fn wait_query_schema_stall(&self) -> Result<String, WyrdTestServerError> {
        let stall = self
            .inner
            .query_stream_stall
            .lock()
            .map_err(|_| WyrdTestServerError::Start("query stall lock poisoned".to_owned()))?
            .last()
            .cloned()
            .ok_or_else(|| WyrdTestServerError::Start("query stall is not scheduled".to_owned()))?;
        let deadline = Duration::from_millis(WyrdServerConfig::default().shutdown.drain_ms);
        tokio::time::timeout(deadline, stall.wait_entered())
            .await
            .map_err(|_| {
                WyrdTestServerError::Start("query schema stall deadline elapsed".to_owned())
            })?;
        let probe = stall.resource_probe().map_err(WyrdTestServerError::Start)?;
        Ok(probe.query_id().as_uuid().to_string())
    }

    /// Captures residual state directly from the production Oracle owners.
    ///
    /// # Errors
    /// Returns a start error when this server does not host an Oracle role.
    pub fn oracle_runtime_inspection(
        &self,
    ) -> Result<OracleRuntimeInspection, WyrdTestServerError> {
        let runtime =
            self.inner.state.bifrost_query().ok_or_else(|| {
                WyrdTestServerError::Start("Oracle runtime is not hosted".to_owned())
            })?;
        let admission = runtime.oracle_runtime_inspection();
        let scribe_pending = self.inner.state.bifrost.scribe_outbox().pending();
        let (spill_directories, spill_files, spill_file_bytes) = self.inspect_oracle_spill()?;
        Ok(OracleRuntimeInspection {
            active_queries: admission.active_queries,
            queued_queries: admission.queued_queries,
            reserved_memory_bytes: admission.reserved_memory_bytes,
            peer_running: admission.peer_running,
            held_grants: admission.held_grants,
            scribe_pending: scribe_pending as u64,
            spill_directories,
            spill_files,
            spill_file_bytes,
        })
    }

    /// Counts Oracle-owned scratch state without exposing local paths.
    ///
    /// # Errors
    ///
    /// Returns a start error when scratch metadata cannot be inspected.
    fn inspect_oracle_spill(&self) -> Result<(u64, u64, u64), WyrdTestServerError> {
        let oracle_root = self.inner.bifrost_data_root.oracle_spill().to_path_buf();
        if !oracle_root.exists() {
            return Ok((0, 0, 0));
        }
        let mut directories = 0_u64;
        let mut files = 0_u64;
        let mut bytes = 0_u64;
        let mut pending = vec![oracle_root];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory)
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?
            {
                let entry = entry.map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
                let metadata = entry
                    .metadata()
                    .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
                if metadata.is_dir() {
                    directories = directories.saturating_add(1);
                    pending.push(entry.path());
                } else if metadata.is_file() {
                    files = files.saturating_add(1);
                    bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
        Ok((directories, files, bytes))
    }

    /// Captures exact durable and in-memory query resource ownership.
    ///
    /// # Errors
    ///
    /// Returns a setup, SQL, conversion, or tail-registry error when the
    /// production-shaped owners cannot provide an exact snapshot.
    pub fn bifrost_query_resource_snapshot(
        &self,
        query_id: &str,
    ) -> Result<BifrostQueryResourceSnapshot, WyrdTestServerError> {
        let probe = self.query_resource_probe(query_id)?;
        let snapshot = probe.snapshot();
        Ok(BifrostQueryResourceSnapshot {
            admission_slots: snapshot.admission_slots,
            memory_bytes: snapshot.memory_bytes,
            peer_slots: snapshot.peer_slots,
        })
    }

    /// Waits on lifecycle notifications until every query resource returns to baseline.
    ///
    /// # Errors
    ///
    /// Returns a lifecycle or inspection error when client cancellation does
    /// not drop the body and release all resources before `shutdown.drain_ms`.
    pub async fn wait_bifrost_query_resources_released(
        &self,
        query_id: &str,
        baseline: BifrostQueryResourceSnapshot,
    ) -> Result<BifrostQueryResourceSnapshot, WyrdTestServerError> {
        let probe = self.query_resource_probe(query_id)?;
        let mut releases = probe.subscribe();
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(WyrdServerConfig::default().shutdown.drain_ms);
        loop {
            let snapshot = self.bifrost_query_resource_snapshot(query_id)?;
            if snapshot == baseline {
                return Ok(snapshot);
            }
            tokio::time::timeout_at(deadline, releases.changed())
                .await
                .map_err(|_| {
                    WyrdTestServerError::Start(format!(
                        "query resource release deadline elapsed: {snapshot:?}"
                    ))
                })?
                .map_err(|_| {
                    WyrdTestServerError::Start("query release notifier closed".to_owned())
                })?;
        }
    }

    /// Resolves the lifecycle observation for one exact Oracle query identity.
    ///
    /// Searches every armed stall for the one bound to `query_id`.
    ///
    /// # Errors
    ///
    /// Returns an error when the stall lock is poisoned or no stalled query
    /// carries that identity.
    fn query_resource_probe(
        &self,
        query_id: &str,
    ) -> Result<Arc<bifrost_oracle::oracle::QueryResourceProbe>, WyrdTestServerError> {
        let stalls = self
            .inner
            .query_stream_stall
            .lock()
            .map_err(|_| WyrdTestServerError::Start("query stall lock poisoned".to_owned()))?
            .clone();
        stalls
            .iter()
            .filter_map(|stall| stall.resource_probe().ok())
            .find(|probe| probe.query_id().as_uuid().to_string() == query_id)
            .ok_or_else(|| {
                WyrdTestServerError::Start(format!(
                    "query resource identity mismatch: requested {query_id}"
                ))
            })
    }

    /// Wake the already-running production Forge scheduler for a test pass.
    ///
    /// The trigger is observation-only plumbing: planning, claims, rewrites,
    /// and catalog commits remain owned by the configured production workers.
    pub fn request_forge_scheduler_pass_for_test(&self) {
        self.inner.forge_scheduler_trigger.request_pass();
    }

    /// Wake the already-running leader maintenance timer for one test pass.
    ///
    /// The pass runs manifest rewrite, snapshot expiry, and expired and orphan
    /// cleanup exactly as one production timer tick does, and counts as one
    /// completed scheduler pass. A replica without the leader term skips it.
    pub fn request_forge_maintenance_pass_for_test(&self) {
        self.inner.forge_scheduler_trigger.request_maintenance();
    }

    /// Return completed production scheduler passes observed by the test trigger.
    #[must_use]
    pub fn completed_forge_scheduler_passes_for_test(&self) -> usize {
        self.inner.forge_scheduler_trigger.completed_passes()
    }

    /// Wait for the production scheduler to return at least `expected` passes.
    pub async fn wait_for_forge_scheduler_passes_for_test(&self, expected: usize) {
        self.inner
            .forge_scheduler_trigger
            .wait_for_passes_at_least(expected)
            .await;
    }

    /// Count non-terminal Forge tasks for one tenant after Scribe publication.
    ///
    /// This read-only probe tells a matrix caller whether a typed Forge
    /// completion wait is causally required; a Scribe flush alone does not
    /// imply that Forge compaction has been scheduled.
    ///
    /// # Errors
    /// Returns an error when the fixture pool cannot be acquired or the
    /// tenant-scoped Forge task query fails.
    pub async fn bifrost_pending_forge_tasks_for_tenant(
        &self,
        tenant: DataTenantId,
    ) -> Result<i64, WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM vala.forge_tasks WHERE data_tenant_id = $1 AND state IN ('ready', 'claimed', 'running', 'prepared')",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&pool)
        .await
        .map_err(sql)
    }

    /// Read every committed hot object one tenant table published, in order.
    ///
    /// Production Scribe tests assert against what actually became durable:
    /// the fenced row identity, the object it names, and the typed promotion
    /// record committed with it. Reading them here — rather than through a
    /// Scribe-internal accessor — is what makes the assertion a statement about
    /// published state instead of writer intent.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture pool cannot be acquired, the query
    /// fails, a recorded size or row count is negative, or a stored promotion
    /// record does not decode as the one shipped version.
    pub async fn published_hot_files_for_test(
        &self,
        tenant: DataTenantId,
        namespace: &str,
        table_name: &str,
    ) -> Result<Vec<PublishedHotFileInspection>, WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        let rows: Vec<PublishedHotFileRow> = sqlx::query_as(
            "SELECT id,file_path,file_size,row_count,file_ordinal,file_checksum,promotion_record,\
             wal_lsn_min,wal_lsn_max \
             FROM vala.file_list \
             WHERE data_tenant_id = $1 AND namespace = $2 AND table_name = $3 \
             ORDER BY wal_lsn_min, file_ordinal",
        )
        .bind(tenant.as_uuid())
        .bind(namespace)
        .bind(table_name)
        .fetch_all(&pool)
        .await
        .map_err(sql)?;
        rows.into_iter()
            .map(|row| {
                Ok(PublishedHotFileInspection {
                    id: row.id,
                    object_key: row.file_path,
                    file_size: u64::try_from(row.file_size).map_err(|_| {
                        WyrdTestServerError::Start(
                            "published hot file has a negative size".to_owned(),
                        )
                    })?,
                    row_count: u64::try_from(row.row_count).map_err(|_| {
                        WyrdTestServerError::Start(
                            "published hot file has a negative row count".to_owned(),
                        )
                    })?,
                    file_ordinal: row.file_ordinal,
                    file_checksum: row.file_checksum.unwrap_or_default(),
                    promotion_record:
                        bifrost_oracle::vortex::promotion::ScribePublishedHotFileV1::from_json(
                            &row.promotion_record,
                        )
                        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
                    wal_lsn_min: u64::try_from(row.wal_lsn_min).map_err(|_| {
                        WyrdTestServerError::Start(
                            "published hot file has a negative WAL lower bound".to_owned(),
                        )
                    })?,
                    wal_lsn_max: u64::try_from(row.wal_lsn_max).map_err(|_| {
                        WyrdTestServerError::Start(
                            "published hot file has a negative WAL upper bound".to_owned(),
                        )
                    })?,
                })
            })
            .collect()
    }

    /// Read the Parquet leaf column paths stored in one tenant table's hot objects.
    ///
    /// Lists the objects through [`Self::published_hot_files_for_test`], reads
    /// each through the table's own FileIO, and returns every footer leaf path
    /// (`events.list.element.attributes.typed_value…`). A journey uses it to
    /// prove what layout Scribe actually stored, which a query result alone
    /// cannot show because both readers unshred before rows leave the scan.
    ///
    /// # Errors
    ///
    /// Returns an error when listing the hot objects fails, the table does not
    /// load, an object cannot be read, or its footer does not parse.
    pub async fn stored_leaf_paths_for_test(
        &self,
        tenant: DataTenantId,
        namespace: BifrostNamespace,
        table_name: &str,
    ) -> Result<BTreeSet<String>, WyrdTestServerError> {
        fn collect_leaf_paths(
            prefix: &str,
            data_type: &arrow::datatypes::DataType,
            paths: &mut BTreeSet<String>,
        ) {
            match data_type {
                arrow::datatypes::DataType::Struct(fields) => {
                    for field in fields {
                        let next = format!("{prefix}.{}", field.name());
                        collect_leaf_paths(&next, field.data_type(), paths);
                    }
                }
                arrow::datatypes::DataType::List(item)
                | arrow::datatypes::DataType::LargeList(item)
                | arrow::datatypes::DataType::FixedSizeList(item, _) => {
                    let next = format!("{prefix}.list.{}", item.name());
                    collect_leaf_paths(&next, item.data_type(), paths);
                }
                arrow::datatypes::DataType::Map(entries, _) => {
                    let next = format!("{prefix}.{}", entries.name());
                    collect_leaf_paths(&next, entries.data_type(), paths);
                }
                _ => {
                    paths.insert(prefix.to_owned());
                }
            }
        }
        let start = |error: &dyn std::fmt::Display| WyrdTestServerError::Start(error.to_string());
        let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, table_name)))
            .map_err(|error| start(&error))?;
        let table = self
            .bifrost_catalog()
            .iceberg_catalog()
            .load_table(&binding.table_ident())
            .await
            .map_err(|error| start(&error))?;
        let mut paths = BTreeSet::new();
        for file in self
            .published_hot_files_for_test(tenant, namespace.as_str(), table_name)
            .await?
        {
            let bytes = table
                .file_io()
                .new_input(&file.object_key)
                .map_err(|error| start(&error))?
                .read()
                .await
                .map_err(|error| start(&error))?;
            let copy = tempfile::NamedTempFile::new().map_err(|error| start(&error))?;
            std::fs::write(copy.path(), &bytes).map_err(|error| start(&error))?;
            let run = bifrost_oracle::vortex::SealedRun::open(copy.path(), tenant)
                .map_err(|error| start(&error))?;
            let schema = run.stored_schema().map_err(|error| start(&error))?;
            for field in schema.fields() {
                collect_leaf_paths(field.name(), field.data_type(), &mut paths);
            }
        }
        Ok(paths)
    }

    /// Wait until no Scribe outbox write is still in flight.
    ///
    /// Every surface stages its decisions on the process Scribe outbox, whose
    /// background writer submits them to Scribe slightly after the request
    /// returns, so a journey that asserts on retained audit first waits for
    /// those writes without closing the outbox. The returned count is the real
    /// residual; a nonzero return within `budget` means writes did not finish.
    ///
    /// # Errors
    ///
    /// This wait itself cannot fail; the `Result` keeps the projected Python
    /// and TypeScript harness signatures unchanged.
    pub async fn wait_oracle_audit_staged(
        &self,
        budget: std::time::Duration,
    ) -> Result<u64, WyrdTestServerError> {
        let residual = self
            .inner
            .state
            .bifrost
            .scribe_outbox()
            .settle(std::time::Instant::now() + budget)
            .await;
        Ok(residual as u64)
    }

    /// Builds the authorized context every retained-audit inspection runs under.
    ///
    /// It is the same context the public query service builds, except that its
    /// principal is the fixed [`AUDIT_INSPECTION_PRINCIPAL`], which is what lets
    /// a retained read exclude the decisions inspection itself commits. It
    /// reads every parent's managed verification rows, so inspection sees the
    /// whole tenant's retained evidence. `kind` is `User` for tables a caller
    /// may query and `System` for the ones only Wyrd reads.
    ///
    /// # Errors
    /// Returns the tenant invariant error when the principal and tenant disagree.
    fn audit_inspection_context(
        &self,
        tenant: DataTenantId,
        kind: wyrd_runtime::PrincipalKind,
    ) -> Result<bifrost_oracle::oracle::AuthorizedQueryContext, WyrdTestServerError> {
        let permission = Permission::bifrost_query_read();
        let principal = wyrd_runtime::Principal::new(
            PrincipalId::new(AUDIT_INSPECTION_PRINCIPAL),
            kind,
            tenant,
            wyrd_runtime::permission::PermissionSet::from_iter([
                permission.clone(),
                Permission::executions_read_any(),
            ]),
        );
        bifrost_oracle::oracle::AuthorizedQueryContext::try_new(
            principal,
            tenant,
            wyrd_spec::request_id::RequestId::now_v7(),
            None,
            wyrd_spec::vala::api::AuthMethod::Internal,
            permission,
        )
        .map_err(|error| WyrdTestServerError::Audit(error.to_string()))
    }

    /// Reads retained audit rows, every selected column projected as text.
    ///
    /// `projection` is the `SELECT` list and must cast each scalar column to
    /// text, so one decoder serves every assertion shape; the Variant `detail`
    /// column is selected as is and rendered as its JSON text. Rows come back
    /// in the tenant's own decision-time order — the order the decisions were made — and the inspector's
    /// own reads are excluded by principal exactly as they are for a count.
    ///
    /// # Errors
    /// Returns the authorization, query, decode, or stream failure. A tenant
    /// that has never published owns no retained table yet, which reads as no
    /// rows rather than a failure.
    pub async fn retained_audit_records(
        &self,
        tenant: DataTenantId,
        projection: &str,
        predicate: &str,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        self.retained_records(
            tenant,
            format!(
                "SELECT {projection} FROM {AUDIT_LOG} WHERE ({predicate}) \
                 AND sub_principal_id <> '{AUDIT_INSPECTION_PRINCIPAL}' \
                 ORDER BY created_at"
            ),
        )
        .await
    }

    /// A tenant SYSTEM read authority over exactly `tables`, held by a
    /// principal minted for it, with that principal's id.
    ///
    /// Retained decisions are then selectable by the principal alone, without
    /// filtering on the permission or outcome under assertion.
    ///
    /// # Errors
    /// Returns the authority error when a table identity cannot be read.
    pub async fn system_read_authority_for_test(
        &self,
        tenant: DataTenantId,
        tables: &[TableRef],
    ) -> Result<(PrincipalId, SystemReadAuthority), SystemReadAuthorityError> {
        let principal = PrincipalId::new(uuid::Uuid::now_v7());
        let state = self.state();
        let authority = SystemReadAuthority::resolve(
            &state.bifrost,
            &state.postgres,
            tenant,
            Some(principal),
            tables,
        )
        .await?;
        Ok((principal, authority))
    }

    /// Every retained decision `principal` acted in, as
    /// `[operation, permission, outcome]` in commit order, once the outbox has
    /// settled.
    ///
    /// # Errors
    /// Returns the settle or retained-history failure.
    pub async fn retained_decisions_by(
        &self,
        tenant: DataTenantId,
        principal: PrincipalId,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        self.await_audit_retained().await?;
        self.retained_audit_records(
            tenant,
            "operation, permission, outcome",
            &format!("act_principal_id = '{principal}'"),
        )
        .await
    }

    /// Reads the tenant's retained `bifrost.traces.spans` rows, every selected
    /// column projected as text, in `(start_time_unix_nano, span_id)` order.
    ///
    /// `projection` is the `SELECT` list and must cast each scalar column to
    /// text, as for [`Self::retained_audit_records`]; `predicate` names the
    /// spans under assertion.
    ///
    /// # Errors
    /// Returns the authorization, query, decode, or stream failure. A tenant
    /// that has never published spans reads as no rows.
    pub async fn retained_span_records(
        &self,
        tenant: DataTenantId,
        projection: &str,
        predicate: &str,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        self.retained_records(
            tenant,
            format!(
                "SELECT {projection} FROM bifrost.traces.spans WHERE ({predicate}) \
                 ORDER BY start_time_unix_nano, span_id"
            ),
        )
        .await
    }

    /// Runs `sql` against the tenant's retained data under the inspection
    /// context, every selected column decoded as text or Variant JSON.
    ///
    /// A journey reads retained tables that have no dedicated reader here,
    /// such as `bifrost.verification.execution_history`, through this one query
    /// path; the audit and span readers frame their SQL around it.
    ///
    /// # Errors
    /// Returns the authorization, query, decode, or stream failure. A table
    /// the tenant has never published reads as no rows.
    pub async fn retained_records(
        &self,
        tenant: DataTenantId,
        sql: String,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        self.retained_records_as(tenant, wyrd_runtime::PrincipalKind::User, sql)
            .await
    }

    /// [`Self::retained_records`] for a table only Wyrd itself reads, such as
    /// `bifrost.system.destination_tests`.
    ///
    /// # Errors
    /// Same as [`Self::retained_records`].
    pub async fn retained_system_records(
        &self,
        tenant: DataTenantId,
        sql: String,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        self.retained_records_as(tenant, wyrd_runtime::PrincipalKind::System, sql)
            .await
    }

    /// Runs `sql` as an inspection principal of `kind`.
    ///
    /// # Errors
    /// Same as [`Self::retained_records`].
    async fn retained_records_as(
        &self,
        tenant: DataTenantId,
        kind: wyrd_runtime::PrincipalKind,
        sql: String,
    ) -> Result<Vec<Vec<Option<String>>>, WyrdTestServerError> {
        use bifrost_oracle::oracle::QueryIpcDecoder;
        use futures_util::StreamExt as _;
        use wyrd_spec::vala::api::QueryStreamFrame;
        use wyrd_spec::vala::error::BifrostError;

        let audit = |error: &dyn std::fmt::Display| WyrdTestServerError::Audit(error.to_string());
        let context = self.audit_inspection_context(tenant, kind)?;
        let stream = self
            .inner
            .state
            .bifrost
            .query_sql(
                context,
                wyrd_spec::vala::api::BifrostQueryRequest {
                    params: Vec::new(),
                    sql,
                    deadline_ms: Some(60_000),
                    profile: false,
                    row_limit: None,
                },
            )
            .await;
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(BifrostError::TableNotFound { .. }) => return Ok(Vec::new()),
            Err(error) => return Err(audit(&error)),
        };
        let mut decoder = QueryIpcDecoder::new();
        let mut records = Vec::new();
        while let Some(frame) = stream.frames.next().await {
            match frame.map_err(|error| audit(&error))? {
                QueryStreamFrame::Schema(schema) => {
                    decoder
                        .accept_schema(&schema.arrow_ipc_schema)
                        .map_err(|error| audit(&error))?;
                }
                QueryStreamFrame::Batch(batch) => {
                    let batch = decoder
                        .accept_batch(&batch.arrow_ipc_batch)
                        .map_err(|error| audit(&error))?;
                    for index in 0..batch.num_rows() {
                        records.push(
                            batch
                                .columns()
                                .iter()
                                .map(|column| audit_cell_text(column.as_ref(), index))
                                .collect::<Result<_, _>>()?,
                        );
                    }
                }
                QueryStreamFrame::Terminal(_) => {}
            }
        }
        Ok(records)
    }

    /// Counts retained audit rows matching one predicate, through the read path.
    ///
    /// The read is fused and strict, so a row Scribe still holds counts the
    /// same as one already in an object.
    ///
    /// `predicate` is the `WHERE` fragment naming the exact rows under
    /// assertion, so one owner serves every shape a journey needs
    /// (operation/resource/outcome, or a single request's decision). Every
    /// query additionally excludes [`AUDIT_INSPECTION_PRINCIPAL`], so a count
    /// of read decisions never counts the inspection reads that produced it.
    ///
    /// A tenant that has never published owns no retained table yet, which is an
    /// honest zero rather than a failure. A public read may also refuse
    /// with the retryable `QueryVisibilityUnavailable` while publication moves
    /// the live cut; that yields `None` so a bounded poll retries instead of
    /// failing early.
    ///
    /// # Errors
    /// Returns the authorization failure or any non-retryable query failure.
    async fn retained_audit_rows(
        &self,
        tenant: DataTenantId,
        predicate: &str,
    ) -> Result<Option<u64>, WyrdTestServerError> {
        use wyrd_spec::error::WyrdError;
        use wyrd_spec::vala::error::BifrostError;

        let context = self.audit_inspection_context(tenant, wyrd_runtime::PrincipalKind::User)?;
        let outcome = AuthorizedQueryRunner::new(
            Arc::clone(&self.inner.state.bifrost),
            context,
            CancellationToken::new(),
        )
        .run(wyrd_spec::vala::api::BifrostQueryRequest {
            params: Vec::new(),
            sql: format!(
                "SELECT operation FROM {AUDIT_LOG} WHERE ({predicate}) \
                 AND sub_principal_id <> '{AUDIT_INSPECTION_PRINCIPAL}'"
            ),
            deadline_ms: Some(60_000),
            profile: false,
            row_limit: None,
        })
        .await;
        match outcome {
            Ok(outcome) => Ok(Some(outcome.rows)),
            Err(WyrdError::Vala {
                error: BifrostError::TableNotFound { .. },
            }) => Ok(Some(0)),
            Err(WyrdError::Vala {
                error: BifrostError::QueryVisibilityUnavailable,
            }) => Ok(None),
            Err(error) => Err(WyrdTestServerError::Audit(error.to_string())),
        }
    }

    /// Waits until retained history holds exactly `expected` rows for `predicate`.
    ///
    /// The Scribe outbox writes in the background, so a read taken immediately
    /// after a decision can honestly precede it. This polls the durable read
    /// rather than sleeping past the writer, and on timeout fails naming the
    /// count it last observed.
    ///
    /// # Errors
    /// Returns the query failure, or a timeout naming the last observed count.
    pub async fn await_retained_audit_count(
        &self,
        tenant: DataTenantId,
        predicate: &str,
        expected: u64,
    ) -> Result<(), WyrdTestServerError> {
        let deadline = std::time::Instant::now() + RETAINED_AUDIT_BUDGET;
        loop {
            let observed = self.retained_audit_rows(tenant, predicate).await?;
            if observed == Some(expected) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(WyrdTestServerError::Audit(format!(
                    "retained `{predicate}` was observed {observed:?} times within \
                     {RETAINED_AUDIT_BUDGET:?} (None: visibility unavailable), expected {expected}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Counts retained rows for `predicate`, retrying only a transient refusal.
    ///
    /// # Errors
    /// Returns the query failure, or a timeout when the published source
    /// stays unavailable for the whole budget.
    async fn retained_audit_count(
        &self,
        tenant: DataTenantId,
        predicate: &str,
    ) -> Result<i64, WyrdTestServerError> {
        let deadline = std::time::Instant::now() + RETAINED_AUDIT_BUDGET;
        loop {
            if let Some(count) = self.retained_audit_rows(tenant, predicate).await? {
                return i64::try_from(count).map_err(|error| {
                    WyrdTestServerError::Audit(format!("retained count does not fit: {error}"))
                });
            }
            if std::time::Instant::now() >= deadline {
                return Err(WyrdTestServerError::Audit(format!(
                    "retained `{predicate}` stayed visibility-unavailable for \
                     {RETAINED_AUDIT_BUDGET:?}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until every decision staged so far is in retained history.
    ///
    /// This is synchronization, never an assertion source: it settles the
    /// process Scribe outbox, and a settled write is one Scribe acknowledged,
    /// which the fused retained read already sees.
    ///
    /// # Errors
    /// Returns a timeout naming the writes still pending.
    pub async fn await_audit_retained(&self) -> Result<(), WyrdTestServerError> {
        let pending = self.wait_oracle_audit_staged(RETAINED_AUDIT_BUDGET).await?;
        if pending != 0 {
            return Err(WyrdTestServerError::Audit(format!(
                "Scribe outbox writes did not finish: {pending} pending after \
                 {RETAINED_AUDIT_BUDGET:?}"
            )));
        }
        Ok(())
    }

    /// Counts retained audit rows whose operation matches one `LIKE` pattern.
    ///
    /// Callers that already settled the Scribe outbox use this to assert on an
    /// operation family (`bifrost.query.stage%`) as well as an exact name.
    ///
    /// # Errors
    /// Returns the retained-history query failure.
    pub async fn retained_audit_operation_count(
        &self,
        tenant: DataTenantId,
        operation: &str,
    ) -> Result<i64, WyrdTestServerError> {
        self.retained_audit_count(tenant, &format!("operation LIKE '{operation}'"))
            .await
    }

    /// Count Bifrost read-decision audit rows for the fixture tenant.
    ///
    /// Agent-surface denial journeys use this test-only probe to prove Gate
    /// rejection occurs before Oracle planning or durable read accounting.
    ///
    /// # Errors
    /// Returns the settle or retained-history failure.
    pub async fn bifrost_read_decision_count(&self) -> Result<i64, WyrdTestServerError> {
        self.bifrost_read_decision_count_for_tenant(self.data_tenant_id())
            .await
    }

    /// Count tenant-bound Bifrost read-decision audit rows.
    ///
    /// The count comes from retained history after the Scribe outbox settles,
    /// so it is cumulative: a retained row stays counted and a before/after
    /// pair measures the reads between them.
    ///
    /// # Errors
    /// Returns the settle or retained-history failure.
    pub async fn bifrost_read_decision_count_for_tenant(
        &self,
        tenant: DataTenantId,
    ) -> Result<i64, WyrdTestServerError> {
        self.await_audit_retained().await?;
        self.retained_audit_count(tenant, &format!("operation = '{READ_DECISION}'"))
            .await
    }

    /// Count the fixture tenant's retained, allowed describes of `fqn`.
    ///
    /// The server stages exactly one `bifrost.bifrost.describe` decision per
    /// describe it serves, so this is the server-observed describe count a
    /// journey uses to prove a writer reused its cached schema. The count
    /// first waits for every decision already staged to be retained.
    ///
    /// # Errors
    /// Returns the settle or retained-history failure.
    pub async fn table_describe_count(&self, fqn: &str) -> Result<i64, WyrdTestServerError> {
        self.await_audit_retained().await?;
        self.retained_audit_count(
            self.data_tenant_id(),
            &format!(
                "operation = 'bifrost.bifrost.describe' AND resource = '{fqn}' \
                 AND outcome = 'allowed'"
            ),
        )
        .await
    }

    /// Read the last qualifying machine exchange of the principal `owner` projects.
    ///
    /// Only an API-key or workload `jwt-bearer` exchange for a Card-bound
    /// Service or Agent writes this timestamp, so a journey proves an excluded
    /// path — an observation, a cached-token request — by reading it unchanged
    /// across that path. `None` means the owner has never authenticated.
    ///
    /// # Errors
    /// Returns an error when the fixture's superuser pool cannot be acquired,
    /// the read fails, or the fixture tenant has no principal bound to `owner`.
    pub async fn last_authenticated_at(
        &self,
        owner: &CardUid,
    ) -> Result<Option<DateTime<Utc>>, WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        sqlx::query_scalar(
            "SELECT last_authenticated_at FROM wyrd.auth_service_accounts \
             WHERE data_tenant_id = $1 AND card_uid = $2",
        )
        .bind(self.data_tenant_id().as_uuid())
        .bind(owner.as_uuid())
        .fetch_one(&pool)
        .await
        .map_err(sql)
    }

    /// Rewrite the registered schema fingerprint of the fixture tenant's table
    /// `fqn`, as a server-side schema change leaves its control row.
    ///
    /// A writer that described the table earlier keeps sealing batches under
    /// the schema it cached, so Scribe's registration lookup now refuses each
    /// of them at the fingerprint fence with
    /// `WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH`. The rewrite is permanent
    /// for the server's lifetime.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Unsupported`] when the tenant has no
    /// registered table `fqn`, and an SQL error when the update fails.
    pub async fn change_table_fingerprint_for_test(
        &self,
        fqn: &str,
    ) -> Result<(), WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        let changed = sqlx::query(
            "UPDATE vala.bifrost_tables SET fingerprint = sha256(fingerprint), updated_at = now() \
             WHERE data_tenant_id = $1 AND fqn = $2",
        )
        .bind(self.data_tenant_id().as_uuid())
        .bind(fqn)
        .execute(&pool)
        .await
        .map_err(sql)?
        .rows_affected();
        if changed != 1 {
            return Err(WyrdTestServerError::Unsupported(format!(
                "no registered table {fqn:?} to change"
            )));
        }
        Ok(())
    }

    /// Count the exact tenant-bound read-decision audit row for one request ID.
    ///
    /// # Errors
    /// Returns the settle or retained-history failure.
    pub async fn bifrost_read_decision_for_request(
        &self,
        tenant: DataTenantId,
        request_id: &str,
    ) -> Result<i64, WyrdTestServerError> {
        self.await_audit_retained().await?;
        self.retained_audit_count(
            tenant,
            &format!("operation = '{READ_DECISION}' AND wyrd_request_id = '{request_id}'"),
        )
        .await
    }

    /// Report the staged backlog of one logical table, or of the whole pod
    /// when `table_name` is `None`, from the Scribe staging owner.
    ///
    /// Live members are durable, unpublished members, ready or claimed; the
    /// same snapshot is published as the `bifrost_scribe_staging_*` gauges.
    ///
    /// # Errors
    ///
    /// Returns an error when this server owns no Scribe or the staging owner
    /// cannot be read.
    pub fn scribe_staging_backlog_for_test(
        &self,
        table_name: Option<&str>,
    ) -> Result<bifrost_oracle::scribe::assembly::StagingBacklog, WyrdTestServerError> {
        self.bifrost_scribe()
            .ok_or_else(|| WyrdTestServerError::Start("server owns no Scribe".to_owned()))?
            .staging_backlog_for_test(table_name)
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Trip the server-owned WAL breaker for a deterministic failure probe.
    pub fn trip_bifrost_wal_disk_full_for_test(&self) -> Result<(), WyrdTestServerError> {
        self.inner
            .state
            .trip_scribe_wal_disk_full_for_test()
            .map_err(WyrdTestServerError::Start)
    }

    /// Fail the next WAL sync after its record is written, faulting only Scribe.
    ///
    /// # Errors
    /// Returns a start error when this server hosts no Scribe.
    pub fn trip_bifrost_wal_sync_fault_for_test(&self) -> Result<(), WyrdTestServerError> {
        self.inner
            .state
            .trip_scribe_wal_sync_fault_for_test()
            .map_err(WyrdTestServerError::Start)
    }

    /// Release the held WAL refusal so a real retirement clears the breaker.
    ///
    /// # Errors
    /// Returns a start error when this server hosts no Scribe.
    pub fn clear_bifrost_wal_disk_full_injection_for_test(
        &self,
    ) -> Result<(), WyrdTestServerError> {
        self.inner
            .state
            .clear_scribe_wal_disk_full_injection_for_test()
            .map_err(WyrdTestServerError::Start)
    }

    /// Return the server-owned Scribe snapshot used by journey inspection.
    pub fn scribe_inspection_snapshot(
        &self,
    ) -> Result<bifrost_oracle::scribe::telemetry::ScribeInspectionSnapshot, WyrdTestServerError>
    {
        self.inner
            .state
            .scribe_inspection_snapshot_for_test()
            .map_err(WyrdTestServerError::Start)
    }

    /// Return the base URL when bound to a real socket.
    #[must_use]
    pub fn base_url(&self) -> Option<&str> {
        match &self.mode {
            Mode::Bound { base_url, .. } => Some(base_url.as_str()),
            Mode::InProcess => None,
        }
    }

    /// The deployment's public origin, without a trailing slash: every
    /// browser mutation must name it as its `Origin`, and every issuer and
    /// callback URL starts with it, whatever listener address serves it.
    #[must_use]
    pub fn public_origin(&self) -> String {
        self.inner
            .state
            .auth
            .public_origin
            .origin()
            .ascii_serialization()
    }

    /// Return the bound socket address when in bound mode.
    #[must_use]
    pub fn bound_addr(&self) -> Option<std::net::SocketAddr> {
        match &self.mode {
            Mode::Bound { addr, .. } => Some(*addr),
            Mode::InProcess => None,
        }
    }

    /// Return the public gRPC endpoint URL when bound to a real socket.
    ///
    /// This is the client-facing listener only. Private peer services are not
    /// mounted here; a peer RPC is reached through [`Self::peer_url`].
    #[must_use]
    pub fn grpc_url(&self) -> Option<String> {
        match &self.mode {
            Mode::Bound {
                grpc_addr, scheme, ..
            } => Some(format!("{scheme}://{grpc_addr}")),
            Mode::InProcess => None,
        }
    }

    /// Return the private Bifrost peer endpoint URL this server advertises.
    ///
    /// The scheme is always `https` because the peer plane is mutually
    /// authenticated; a caller still needs the peer client identity and a
    /// purpose ticket to be admitted.
    #[must_use]
    pub fn peer_url(&self) -> Option<String> {
        self.peer_bind.map(|bind| format!("https://{bind}"))
    }

    /// Return this server's peer certificate, key, and trust-root paths.
    #[must_use]
    pub fn peer_tls(&self) -> Option<&TestBifrostPeerTls> {
        self.peer_tls.as_ref()
    }

    /// Return the placeholder API key (full bootstrap is complex).
    #[must_use]
    pub fn api_key(&self) -> &SecretString {
        &self.inner.api_key
    }

    /// Return the server state for focused assertions.
    #[must_use]
    pub fn state(&self) -> &AppState {
        &self.inner.state
    }

    /// Records one confirmed effect on the managed object at `path` through
    /// the server's shared storage recorder, exactly as a storage writer
    /// would after its backend confirmed it, and waits until the inventory
    /// accepts the fact.
    ///
    /// Tests use it to replay a fact that lands late, such as a completion
    /// acknowledged after its Card was deleted, without touching the bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdTestServerError::Io`] when `path` is never recorded,
    /// the inventory is full or unbound, or the fact is not acknowledged.
    pub async fn record_object_for_test(
        &self,
        path: &wyrd_storage::tenant_path::ValidatedPath,
        state: wyrd_spec::storage::ObjectState,
        size_bytes: u64,
        detail: wyrd_spec::storage::ObjectDetail,
    ) -> Result<(), WyrdTestServerError> {
        let io = |error: &dyn std::fmt::Display| WyrdTestServerError::Io(error.to_string());
        let pending = self
            .inner
            .state
            .storage
            .reserve_fact(path, state)
            .map_err(|error| io(&error))?
            .ok_or_else(|| io(&format!("{} is never recorded", path.full)))?;
        let mut acks = wyrd_storage::recorded::ObjectAcks::default();
        acks.push(Some(
            pending
                .confirm(state, size_bytes, detail)
                .ok_or_else(|| io(&"the inventory recorder is unbound"))?,
        ));
        acks.wait(Duration::from_secs(30))
            .await
            .map_err(|error| io(&error))
    }

    /// Reclaim expired Forge attempts through a production worker instance.
    ///
    /// # Errors
    ///
    /// Returns an error when Forge is absent, the worker cannot be built, or
    /// production SQL/scratch reclamation fails.
    pub async fn reclaim_expired_forge_attempts_for_test(
        &self,
        cap: u32,
    ) -> Result<Vec<(Uuid, Uuid)>, WyrdTestServerError> {
        let forge = self
            .inner
            .state
            .forge_coordinator()
            .ok_or_else(|| WyrdTestServerError::Start("Forge is not composed".to_owned()))?;
        ForgeWorker::new(
            Arc::clone(forge),
            ForgeWorkerConfig::default(),
            Uuid::now_v7(),
        )
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?
        .reclaim_expired_attempts_for_test(cap)
        .await
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Injects a private Scribe discovery outage for one test-tier journey.
    pub fn set_tail_discovery_unavailable_for_test(&self, unavailable: bool) {
        if let Some(query) = self.inner.state.bifrost_query() {
            query
                .oracle()
                .set_tail_discovery_unavailable_for_test(unavailable);
        }
    }

    /// Cancels the one composed process token and observes both selected role owners.
    ///
    /// # Errors
    /// Returns a start error when the test pod does not select both Scribe and Oracle.
    pub fn cancel_and_observe_shared_bifrost_shutdown_for_test(
        &self,
    ) -> Result<(bool, bool), WyrdTestServerError> {
        let scribe = self
            .inner
            .state
            .bifrost
            .scribe()
            .ok_or_else(|| WyrdTestServerError::Start("Scribe is not composed".to_owned()))?;
        let oracle = self
            .inner
            .state
            .bifrost
            .oracle()
            .ok_or_else(|| WyrdTestServerError::Start("Oracle is not composed".to_owned()))?;
        self.inner.state.shutdown_token.cancel();
        Ok((
            scribe.process_shutdown_observed_for_test(),
            oracle.process_shutdown_observed_for_test(),
        ))
    }

    /// Return the production Forge process role selected for this server.
    #[must_use]
    pub const fn forge_process_role(&self) -> ServerTarget {
        self.inner.forge_process_role
    }

    /// Wake the production Forge scheduler supervisor for one pass.
    pub fn trigger_forge_scheduler_for_test(&self) {
        self.inner.forge_scheduler_trigger.request_pass();
    }

    /// Return the scheduler trigger retained by this server.
    #[must_use]
    pub fn forge_scheduler_trigger_for_test(&self) -> ForgeSchedulerTrigger {
        self.inner.forge_scheduler_trigger.clone()
    }

    /// Return the manual Forge clock control shared by derived fixtures.
    #[must_use]
    pub fn forge_clock(&self) -> ForgeClockControl {
        self.inner.forge_clock.clone()
    }

    /// Return passive controls for the object store used by the supervised Forge owner.
    #[must_use]
    pub fn forge_object_store_control_for_test(&self) -> Option<Arc<ForgeObjectStoreControl>> {
        self.inner.forge_object_store.as_ref().map(Arc::clone)
    }

    /// Return the probe observing ranged reads on this server's Bifrost store.
    #[must_use]
    pub fn object_reads_for_test(&self) -> &Arc<ObjectReadProbe> {
        &self.inner.object_reads
    }

    /// Classifies one object through this node's production orphan predicate.
    ///
    /// The verdict is produced by the retained production protection loader and
    /// its single eligibility truth, not by a harness reimplementation, so a
    /// journey can observe what a collection pass on this node would decide
    /// about a named object without driving a destructive pass to find out.
    /// That matters while another process holds a catalog commit open: the
    /// node executing the rewrite cannot answer, and this one can.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdTestServerError::Start`] when this node composes no Forge
    /// coordinator, and the production catalog, SQL, object-metadata, or
    /// path-validation failure when the proof cannot be assembled.
    pub async fn forge_gc_eligibility_for_test(
        &self,
        binding: &TenantTableBinding,
        path: &str,
    ) -> Result<String, WyrdTestServerError> {
        self.inner
            .state
            .forge()
            .and_then(|forge| forge.coordinator())
            .ok_or_else(|| {
                WyrdTestServerError::Start("Forge coordinator is not composed".to_owned())
            })?
            .gc_eligibility_for_test(binding, path)
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Return deterministic expiration gates from the supervised Forge owner.
    #[must_use]
    pub fn forge_expiry_controls_for_test(
        &self,
    ) -> Option<bifrost_oracle::forge::ExpiryTestControls> {
        self.inner
            .state
            .forge()
            .and_then(|forge| forge.coordinator())
            .map(|forge| forge.expiry_controls_for_test())
    }

    /// Arm the canonical one-shot Prepared audit failure on the composed Forge owner.
    ///
    /// # Errors
    ///
    /// Returns an error when this server has no Forge coordinator.
    pub fn fail_next_forge_prepared_audit_for_test(&self) -> Result<(), WyrdTestServerError> {
        let forge = self
            .inner
            .state
            .forge()
            .and_then(|forge| forge.coordinator())
            .ok_or_else(|| {
                WyrdTestServerError::Start("Forge coordinator is not composed".to_owned())
            })?;
        forge.fail_next_prepared_live_transition_for_test();
        Ok(())
    }

    /// Arm one failure after maintenance commits Prepared task evidence.
    ///
    /// # Errors
    ///
    /// Returns an error when this server has no Forge worker.
    pub fn fail_after_forge_maintenance_prepared_for_test(
        &self,
    ) -> Result<(), WyrdTestServerError> {
        let worker = self
            .inner
            .state
            .forge()
            .and_then(|forge| forge.worker())
            .ok_or_else(|| WyrdTestServerError::Start("Forge worker is not composed".to_owned()))?;
        worker.fail_after_maintenance_prepared_for_test();
        Ok(())
    }

    /// Return the stable node identity assigned by the cluster harness.
    #[must_use]
    pub fn node_id(&self) -> NodeId {
        self.inner.node_id
    }

    /// Create one tenant-qualified table through the retained production catalog.
    ///
    /// # Errors
    ///
    /// Returns the catalog error when validation, creation, or durable metadata
    /// publication fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops waiting for catalog completion. The production
    /// catalog remains authoritative for whether the idempotent table creation
    /// committed before cancellation.
    pub async fn create_bifrost_table_for_test(
        &self,
        request: bifrost_oracle::catalog::CreateTableRequest,
    ) -> Result<(), WyrdTestServerError> {
        self.inner
            .bifrost_catalog
            .create_table(request)
            .await
            .map(|_| ())
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Provision the canonical traces/spans table for one test tenant.
    ///
    /// # Errors
    /// Returns an error when the built-in definition or catalog operation is
    /// unavailable.
    pub async fn ensure_traces_spans_table_for_test(
        &self,
        tenant: DataTenantId,
    ) -> Result<(), WyrdTestServerError> {
        self.ensure_builtin_table_for_test(tenant, "traces", "spans")
            .await
    }

    /// Provision one canonical built-in table for a test tenant.
    ///
    /// Built-ins are created eagerly at startup and by [`Self::seed_tenant`];
    /// a tenant seeded directly through the Postgres fixture after boot gets
    /// neither, and ingest never creates one, so such a test asks for it here
    /// or for the whole inventory through
    /// [`Self::ensure_builtin_tables_for_test`]. Repeating it is a no-op.
    ///
    /// # Errors
    /// Returns an error when no built-in owns `namespace.name` or the catalog
    /// cannot create it.
    pub async fn ensure_builtin_table_for_test(
        &self,
        tenant: DataTenantId,
        namespace: &str,
        name: &str,
    ) -> Result<(), WyrdTestServerError> {
        let definition =
            bifrost_oracle::tables::builtin_table(namespace, name).ok_or_else(|| {
                WyrdTestServerError::Start(format!("missing {namespace} {name} built-in"))
            })?;
        self.inner
            .bifrost_catalog
            .ensure_builtin(tenant, definition, Attribution::unresolved())
            .await
            .map(|_| ())
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Return the publisher paired with this server's Forge inbox.
    #[must_use]
    pub fn forge_publisher(&self) -> StagingFilePublisher {
        self.inner.forge_publisher.clone()
    }

    /// Inspect durable Forge task state without requiring an Iceberg snapshot.
    ///
    /// # Errors
    ///
    /// Returns fixture-pool, SQL, or negative-count invariant errors.
    pub async fn inspect_forge_workflow_for_test(
        &self,
        tenant: DataTenantId,
        table: &str,
    ) -> Result<ForgeWorkflowInspection, WyrdTestServerError> {
        self.inspect_forge_workflow_ref_for_test(
            tenant,
            &TableRef::new(BifrostNamespace::Bifrost, table),
        )
        .await
    }

    /// Inspect durable Forge task state for one namespace-qualified
    /// table without requiring an Iceberg snapshot.
    ///
    /// This is the authoritative body; the `&str` form above is the
    /// `bifrost.bifrost` shorthand every built-in journey uses.
    ///
    /// # Errors
    ///
    /// Returns fixture-pool, SQL, or negative-count invariant errors.
    pub async fn inspect_forge_workflow_ref_for_test(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> Result<ForgeWorkflowInspection, WyrdTestServerError> {
        let namespace = table.namespace.as_str();
        let table = table.name.as_str();
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        let tasks = sqlx::query_as::<_, (String, String)>(
            "SELECT strategy,state FROM vala.forge_tasks WHERE data_tenant_id=$1 AND catalog_name='wyrd-redux' AND namespace_name=$2 AND table_name=$3 ORDER BY created_at,task_id",
        )
        .bind(tenant.as_uuid())
        .bind(namespace)
        .bind(table)
        .fetch_all(&pool)
        .await
        .map_err(sql)?;
        let (active_claims, active_attempts) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT count(*) FILTER (WHERE claimed_by IS NOT NULL AND state IN ('claimed','running','prepared')),count(DISTINCT attempt_id) FILTER (WHERE attempt_id IS NOT NULL AND state IN ('claimed','running','prepared')) FROM vala.forge_tasks WHERE data_tenant_id=$1 AND catalog_name='wyrd-redux' AND namespace_name=$2 AND table_name=$3",
        )
        .bind(tenant.as_uuid())
        .bind(namespace)
        .bind(table)
        .fetch_one(&pool)
        .await
        .map_err(sql)?;
        let uncompacted_staging_files = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM vala.file_list WHERE data_tenant_id=$1 AND namespace=$2 AND table_name=$3 AND NOT compacted",
        )
        .bind(tenant.as_uuid())
        .bind(namespace)
        .bind(table)
        .fetch_one(&pool)
        .await
        .map_err(sql)?;
        Ok(ForgeWorkflowInspection {
            tasks,
            active_claims: u64::try_from(active_claims).map_err(|_| {
                WyrdTestServerError::Start("negative Forge active claim count".to_owned())
            })?,
            active_attempts: u64::try_from(active_attempts).map_err(|_| {
                WyrdTestServerError::Start("negative Forge active attempt count".to_owned())
            })?,
            uncompacted_staging_files: u64::try_from(uncompacted_staging_files).map_err(|_| {
                WyrdTestServerError::Start("negative uncompacted staging file count".to_owned())
            })?,
        })
    }

    /// Return the Bifrost catalog this server's production surfaces read through.
    ///
    /// Exposing the owner rather than a projection is deliberate: a visibility
    /// proof has to call the same `pin_sealed_table` an Oracle read calls, so
    /// what it observes is the production cut and not a test reconstruction of
    /// one.
    #[must_use]
    pub fn bifrost_catalog(&self) -> Arc<BifrostCatalog> {
        Arc::clone(&self.inner.bifrost_catalog)
    }

    /// Return the Scribe retained by this server's production ingest runtime.
    #[must_use]
    pub fn bifrost_scribe(&self) -> Option<Arc<ScribeImpl>> {
        self.inner.state.bifrost_scribe_for_test().cloned()
    }

    /// Install a deterministic barrier at the public Bifrost write seam.
    ///
    /// # Errors
    /// Returns an error when this server was started without a Bifrost Scribe.
    pub fn stall_next_bifrost_write(
        &self,
    ) -> Result<Arc<bifrost_oracle::scribe::IngestStall>, WyrdTestServerError> {
        self.bifrost_scribe()
            .map(|scribe| scribe.stall_next_ingest_for_test())
            .ok_or_else(|| WyrdTestServerError::Start("server has no Bifrost Scribe".to_owned()))
    }

    /// Install a deterministic barrier holding the next Bifrost write into
    /// `table`, a fully qualified table name, while every other write passes.
    ///
    /// # Errors
    /// Returns an error when this server was started without a Bifrost Scribe.
    pub fn stall_next_bifrost_write_into(
        &self,
        table: &str,
    ) -> Result<Arc<bifrost_oracle::scribe::IngestStall>, WyrdTestServerError> {
        self.bifrost_scribe()
            .map(|scribe| scribe.stall_next_ingest_into_for_test(table))
            .ok_or_else(|| WyrdTestServerError::Start("server has no Bifrost Scribe".to_owned()))
    }

    /// Hold every Bifrost write into `table`, a fully qualified table name,
    /// until the returned barrier is released or dropped, while every other
    /// write passes.
    ///
    /// Outbox lanes write one table concurrently, so a test that needs the
    /// outbox to stay full holds the table rather than its next write.
    ///
    /// # Errors
    /// Returns an error when this server was started without a Bifrost Scribe.
    pub fn stall_bifrost_writes_into(
        &self,
        table: &str,
    ) -> Result<bifrost_oracle::scribe::HeldIngestStall, WyrdTestServerError> {
        self.bifrost_scribe()
            .map(|scribe| scribe.stall_ingest_into_until_released_for_test(table))
            .ok_or_else(|| WyrdTestServerError::Start("server has no Bifrost Scribe".to_owned()))
    }

    /// Hold process memory as verification work so at most `leave` bytes stay
    /// free until the returned hold drops: under the contended pressure that
    /// leaves, a direct hosted Python operation waits for admission, a queued
    /// one returns to the queue, and retained request bytes that do not fit
    /// are refused.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Errors
    /// Returns an error when this server hosts no Verifier blocks.
    pub fn occupy_hosted_memory(&self, leave: u64) -> Result<OccupiedForTest, WyrdTestServerError> {
        Ok(self.hosted_sandbox()?.occupy_for_test(leave))
    }

    /// Wait until exactly `count` hosted Python operations wait for process
    /// admission, such as a verification paused by critical process
    /// pressure, or one that stopped waiting.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::HostedWaitersNotReached`] with the last
    /// count when `timeout` elapses first, and an error when this server
    /// hosts no Verifier blocks.
    pub async fn wait_for_hosted_waiters(
        &self,
        count: usize,
        timeout: Duration,
    ) -> Result<(), WyrdTestServerError> {
        let sandbox = self.hosted_sandbox()?;
        let deadline = Instant::now() + timeout;
        loop {
            let last = sandbox.waiting();
            if last == count {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WyrdTestServerError::HostedWaitersNotReached {
                    expected: count,
                    timeout,
                    last,
                });
            }
            // ponytail: the sandbox publishes no waiter-change signal, so this
            // polls; add one if a test ever needs a tighter wake.
            tokio::time::sleep(HOSTED_WAITERS_POLL_INTERVAL.min(deadline - now)).await;
        }
    }

    /// The hosted Python sandbox of this server's Verifier blocks.
    ///
    /// # Errors
    /// Returns an error when this server hosts no Verifier blocks.
    fn hosted_sandbox(
        &self,
    ) -> Result<&Arc<wyrd_server_verification::hosted::sandbox::Sandbox>, WyrdTestServerError> {
        self.inner
            .state
            .verification
            .blocks()
            .map(|blocks| blocks.sandbox())
            .ok_or_else(|| WyrdTestServerError::Start("server hosts no Verifier blocks".to_owned()))
    }

    /// Return the fixture tenant id.
    #[must_use]
    pub fn data_tenant_id(&self) -> DataTenantId {
        self.inner.fixture.data_tenant_id()
    }

    /// Return the cross-tenant operator pool for platform-plane test setup.
    ///
    /// The platform control plane lives outside row-level security, so a test
    /// that establishes or inspects an administrative root reaches it through
    /// this boundary rather than the tenant pool.
    #[must_use]
    pub fn operator_pool(&self) -> OperatorPool {
        self.inner.fixture.operator_pool().clone()
    }

    /// Establish this deployment's platform administrative root.
    ///
    /// Test-support for journeys that need a platform session. It exists here
    /// rather than in each suite so an SDK journey does not have to depend on
    /// the server crate to reach one server-owned initialization step.
    ///
    /// The credential is read back out of the disclosure the operation writes,
    /// because that disclosure is the only place it exists — exactly as it is
    /// for an operator reading their terminal.
    ///
    /// # Errors
    /// Returns an error when the deployment is already initialized, the
    /// platform store write fails, or the disclosure does not name a
    /// credential.
    pub async fn initialize_platform_root(&self) -> Result<SecretString, WyrdTestServerError> {
        let mut disclosure = Vec::new();
        wyrd_server::boot::init::initialize_platform_root(&self.operator_pool(), &mut disclosure)
            .await
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        let disclosed = String::from_utf8(disclosure)
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        disclosed
            .lines()
            .find(|line| line.starts_with("wyrd_global_"))
            .map(|line| secrecy::SecretString::from(line.to_owned()))
            .ok_or_else(|| {
                WyrdTestServerError::Io(
                    "initialization disclosed no platform credential".to_owned(),
                )
            })
    }

    /// Move the last fresh proof of every platform console session ten
    /// minutes into the past, as if the shared five-minute proof window had
    /// passed since its sign-in or re-authentication.
    ///
    /// Test-support for browser journeys that must reach a destructive
    /// console change asking for fresh proof without waiting out the window.
    /// Sessions stay live: only their proof ages, never their idle or
    /// absolute deadlines.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Sql`] when the update fails.
    pub async fn stale_platform_console_proof(&self) -> Result<(), WyrdTestServerError> {
        sqlx::query(
            "UPDATE platform.browser_sessions SET fresh_at = fresh_at - interval '10 minutes'",
        )
        .execute(self.operator_pool().pool())
        .await
        .map(drop)
        .map_err(|error| WyrdTestServerError::Sql(error.to_string()))
    }

    /// Remove platform resource `resource` from every platform principal's
    /// grant, as if an administrator had withdrawn it.
    ///
    /// Test-support for journeys that must show a signed-in platform
    /// administrator refused one platform capability: every administrator
    /// is registered with the whole platform grant and no route narrows it.
    /// The next authorization of a live session sees the narrower grant.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Sql`] when the update fails.
    pub async fn withdraw_platform_permission(
        &self,
        resource: &str,
    ) -> Result<(), WyrdTestServerError> {
        sqlx::query(
            "UPDATE platform.principal_grants SET permissions = \
             (SELECT COALESCE(jsonb_agg(grant_), '[]'::jsonb) \
              FROM jsonb_array_elements(permissions) grant_ WHERE grant_->>'resource' <> $1)",
        )
        .bind(resource)
        .execute(self.operator_pool().pool())
        .await
        .map(drop)
        .map_err(|error| WyrdTestServerError::Sql(error.to_string()))
    }

    /// Mint the session a registered administrator gets after federated login.
    ///
    /// Stands in for the provider round trip, not for anything the server
    /// decides: this is the same issuance the callback performs once a provider
    /// token has been verified and resolved to a pre-registered principal, so a
    /// journey can exercise what that administrator may then do without a live
    /// identity provider in the lane.
    ///
    /// The principal's own pre-registration supplies the issuer and claim, and
    /// the subject the provider would have asserted is derived from the
    /// principal id, so the first call exercises the real pin and every later
    /// one resolves it.
    ///
    /// # Errors
    /// Returns an error when the principal has no registration, is unknown or
    /// not active, or when the session cannot be signed.
    pub async fn federated_platform_session(
        &self,
        principal_id: Uuid,
    ) -> Result<SecretString, WyrdTestServerError> {
        let (issuer, match_claim): (String, String) = sqlx::query_as(
            "SELECT issuer, match_claim FROM platform.principal_identities
              WHERE principal_id = $1",
        )
        .bind(principal_id)
        .fetch_one(self.operator_pool().pool())
        .await
        .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;

        wyrd_auth::platform_sessions::PlatformSessions::new(
            self.operator_pool(),
            std::sync::Arc::clone(&self.inner.issuing_key),
            std::sync::Arc::clone(self.inner.state.bifrost.scribe_outbox()) as _,
        )
        .issue_federated(
            &issuer,
            &format!("subject-{principal_id}"),
            Some(&match_claim),
            "test-platform-session",
        )
        .await
        .map_err(|error| WyrdTestServerError::Auth(error.to_string()))
    }

    /// Return a clone of the app Postgres pool for direct SQL in tests.
    #[must_use]
    pub fn app_pool(&self) -> sqlx::PgPool {
        self.inner.fixture.app_pool().clone()
    }

    /// Return the deterministic public verifying key.
    #[must_use]
    pub fn verifying_key(&self) -> &VerifyingKey {
        crate::keys::verifying_key()
    }

    /// Return a virtual-clock handle.
    #[must_use]
    pub fn clock(&self) -> ClockHandle {
        ClockHandle::new()
    }

    /// Advance the virtual clock.
    pub async fn advance(&self, duration: Duration) {
        self.clock().advance(duration).await;
    }

    /// Route a request through the in-process router.
    ///
    /// # Errors
    /// Returns an error if the router fails.
    pub async fn oneshot(&self, req: Request<Body>) -> Result<Response<Body>, WyrdTestServerError> {
        self.raw_call(req).await
    }

    /// Route a request through the in-process router with an access token header.
    ///
    /// # Errors
    /// Returns an error if the request cannot be augmented or the router fails.
    pub async fn oneshot_authenticated(
        &self,
        jwt: &str,
        mut req: Request<Body>,
    ) -> Result<Response<Body>, WyrdTestServerError> {
        req.headers_mut().insert(
            "x-wyrd-access-token",
            HeaderValue::from_str(&format!("Bearer {jwt}"))
                .map_err(|error| WyrdTestServerError::Io(error.to_string()))?,
        );
        self.raw_call(req).await
    }

    /// Bootstrap a user principal through fixture SQL.
    ///
    /// # Errors
    /// Returns an error when SQL writes or test JWT minting fail.
    pub async fn bootstrap_user(
        &self,
        name: &str,
        roles: &[&str],
    ) -> Result<Bootstrap, WyrdTestServerError> {
        self.bootstrap_user_in_tenant(self.data_tenant_id(), name, roles)
            .await
    }

    /// Bootstrap a user principal of `tenant_id` holding provider-sourced
    /// `roles` through fixture SQL, signed in through the production login
    /// grant. A role [`Self::seed_role`] seeded binds at its seeded scopes,
    /// any other tenant-wide.
    ///
    /// # Errors
    /// Returns an error when SQL writes or test JWT minting fail.
    pub async fn bootstrap_user_in_tenant(
        &self,
        tenant_id: DataTenantId,
        name: &str,
        roles: &[&str],
    ) -> Result<Bootstrap, WyrdTestServerError> {
        let user_id = Uuid::now_v7();
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        insert_user(
            &mut conn,
            user_id,
            Some(&format!("{name}@test.wyrd")),
            "password",
            None,
        )
        .await
        .map_err(sql)?;
        // A signed-in User's roles come from its identity provider, each bound
        // at the scopes it was seeded with; an unknown role is a fixture
        // error, never silently dropped.
        for role in roles {
            for (part, scope) in seeded_role_bindings(tenant_id, role) {
                let role_id = lookup_role_id(&mut conn, &part).await?;
                insert_role_binding(
                    &mut conn,
                    Uuid::now_v7(),
                    role_id,
                    subject_columns(user_id, PrincipalTable::User),
                    &scope,
                    RoleSource::Idp,
                )
                .await
                .map_err(sql)?;
            }
        }
        advance_authorization_revision(&mut conn)
            .await
            .map_err(sql)?;
        // Mint through the production login grant, as a signed-in User is.
        let issuer = self
            .inner
            .state
            .auth
            .tenant_issuer(self.inner.state.bifrost.scribe_outbox())
            .ok_or_else(|| WyrdTestServerError::Auth("no issuing key".to_owned()))?;
        let exchanged = issuer
            .issue(
                &mut conn,
                user_id,
                TenantGrant::OidcLogin,
                "test-bootstrap-user",
            )
            .await
            .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
        conn.commit().await.map_err(sql)?;
        Ok(Bootstrap::User {
            id: PrincipalId::new(user_id),
            jwt: exchanged.access_token.expose_secret().to_owned(),
        })
    }

    /// Create a local password User `name` holding the built-in `roles`, sign
    /// them in through the production password login, and create one of
    /// their own keys limited to `ceiling` through the production personal
    /// key route; returns the User and the key, which the caller exchanges.
    ///
    /// # Errors
    /// Returns an error when the User cannot be created or either route
    /// refuses.
    pub async fn bootstrap_user_key(
        &self,
        name: &str,
        roles: &[&str],
        ceiling: &[&str],
    ) -> Result<(PrincipalId, SecretString), WyrdTestServerError> {
        let (id, _, key) = self
            .bootstrap_password_user_key_in_tenant(
                self.data_tenant_id(),
                self.pg_fixture().tenant_slug(),
                name,
                roles,
                ceiling,
            )
            .await?;
        Ok((id, key))
    }

    /// Create a local password User `name` in `tenant_id` (route slug `slug`)
    /// holding `roles` with a generated password, returning
    /// `(id, username, password)`.
    ///
    /// # Errors
    /// Returns an error when hashing the password or inserting the User fails.
    pub async fn bootstrap_password_user_in_tenant(
        &self,
        tenant_id: DataTenantId,
        name: &str,
        roles: &[&str],
    ) -> Result<(PrincipalId, String, SecretString), WyrdTestServerError> {
        let password = format!("fixture user {}", Uuid::now_v7());
        let verifier = wyrd_auth::passwords::hash_password(SecretString::from(password.clone()))
            .await
            .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
        let roles = roles
            .iter()
            .map(|role| wyrd_spec::auth::ScopedRoleAssignment {
                role: (*role).to_owned(),
                scope: wyrd_spec::auth::PermissionScope::All,
            })
            .collect::<Vec<_>>();
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let user_id = wyrd_auth::passwords::create_local_user(&mut conn, name, &verifier, &roles)
            .await
            .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
        conn.commit().await.map_err(sql)?;
        Ok((
            PrincipalId::new(user_id),
            name.to_owned(),
            SecretString::from(password),
        ))
    }

    /// Create a local password User `name` in `tenant_id` (route slug `slug`)
    /// holding `roles`, sign them in through the production password login,
    /// and create a personal API key limited to `ceiling`; returns
    /// `(id, password, api_key)`.
    ///
    /// # Errors
    /// Returns an error when the User cannot be created, signed in, or issued
    /// a personal key.
    pub async fn bootstrap_password_user_key_in_tenant(
        &self,
        tenant_id: DataTenantId,
        slug: &str,
        name: &str,
        roles: &[&str],
        ceiling: &[&str],
    ) -> Result<(PrincipalId, SecretString, SecretString), WyrdTestServerError> {
        let (user_id, username, password) = self
            .bootstrap_password_user_in_tenant(tenant_id, name, roles)
            .await?;
        let cookie = crate::human_login::oneshot_password_cookie(
            self,
            &self.public_origin(),
            slug,
            &username,
            password.expose_secret(),
        )
        .await?;
        let (_, issued) = self
            .browser_json(
                &format!("/v1/tenants/{slug}/principals/{user_id}/credentials"),
                Some(&cookie),
                &serde_json::json!({ "name": name, "permission_ceiling": ceiling, "expires_in": 3600 }),
            )
            .await?;
        let key = issued["credential"]
            .as_str()
            .ok_or_else(|| WyrdTestServerError::Auth("issuance returned no key".to_owned()))?;
        Ok((user_id, password, SecretString::from(key.to_owned())))
    }

    /// Store `count` more keys owned by User `user`, all created at one
    /// instant so every page boundary between them is a creation-time tie;
    /// returns their ids. The keys hold no usable secret: they exist to page
    /// metadata, never to exchange.
    ///
    /// # Errors
    /// Returns an error when the tenant connection or the insert fails,
    /// including when `user` names no User in the fixture tenant.
    pub async fn seed_user_keys(
        &self,
        user: PrincipalId,
        count: usize,
    ) -> Result<Vec<Uuid>, WyrdTestServerError> {
        let count = i32::try_from(count)
            .map_err(|_| WyrdTestServerError::Auth("too many keys".to_owned()))?;
        let mut conn = self.tenant_conn().await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            r#"
            INSERT INTO wyrd.auth_api_keys (
                id, data_tenant_id, principal_id, user_id, prefix, key_hash,
                sub_principal_id, act_principal_id, name, permission_ceiling, expires_at
            )
            SELECT gen_random_uuid(), $1, $2, $2, 'wyrd_sk_seed_' || gen_random_uuid(),
                   md5(gen_random_uuid()::text), $2, $2, 'seeded-' || n, '["cards:read"]',
                   statement_timestamp() + interval '1 hour'
              FROM generate_series(1, $3) AS n
            RETURNING id
            "#,
        )
        .bind(conn.data_tenant_id().as_uuid())
        .bind(user.as_uuid())
        .bind(count)
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(ids)
    }

    /// POST `body` to `uri` as a same-origin browser with `cookie`; returns the
    /// response headers and JSON body of a success.
    ///
    /// # Errors
    /// Returns an error when the route fails or refuses.
    async fn browser_json(
        &self,
        uri: &str,
        cookie: Option<&str>,
        body: &serde_json::Value,
    ) -> Result<(axum::http::HeaderMap, serde_json::Value), WyrdTestServerError> {
        let mut request = Request::post(uri)
            .header(header::ORIGIN, self.public_origin())
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let request = request
            .body(Body::from(body.to_string()))
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        let response = self.raw_call(request).await?;
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        if !status.is_success() {
            return Err(WyrdTestServerError::Auth(format!(
                "{uri} answered {status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        let body = serde_json::from_slice(&bytes)
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        Ok((headers, body))
    }

    /// Bootstrap a Service principal through fixture SQL.
    ///
    /// # Errors
    /// Returns an error when SQL writes or API-key hashing fail.
    pub async fn bootstrap_service(
        &self,
        name: &str,
        roles: &[&str],
    ) -> Result<Bootstrap, WyrdTestServerError> {
        self.bootstrap_machine(name, roles, CardKind::Service).await
    }

    /// Bootstrap a Service principal under an explicit tenant.
    ///
    /// The tenant-scoped analogue of [`Self::bootstrap_service`]: the service
    /// account and its API key are written through the supplied tenant's
    /// [`TenantConn`], and the generated key carries that tenant in its prefix
    /// so [`Self::exchange_api_key`] resolves the same tenant. Multi-tenant
    /// tests use this to mint a per-tenant admin that authors through the CLI.
    ///
    /// # Errors
    /// Returns an error when SQL writes or API-key hashing fail.
    pub async fn bootstrap_service_in_tenant(
        &self,
        tenant_id: DataTenantId,
        name: &str,
        roles: &[&str],
    ) -> Result<Bootstrap, WyrdTestServerError> {
        self.bootstrap_machine_in_tenant(tenant_id, name, roles, CardKind::Service)
            .await
    }

    /// Issue an API key for a registered Service Card's family runtime account.
    ///
    /// [`Self::bootstrap_service`] mints an unrestricted account over a fresh
    /// fixture Card. An observation or scheduling journey instead needs the
    /// family's unique runtime account: registration creates no principal, so
    /// the account restricted to the Card's family is reused or created here,
    /// granted the requested roles, and handed one API key. The returned
    /// [`Bootstrap::Machine`] carries `card_ref`, whose uid the caller selects
    /// as the request root. The supplied `card_ref` must already be registered
    /// in the fixture tenant.
    ///
    /// # Errors
    /// Returns an error when the Card is not a Service, or when SQL
    /// writes or API-key hashing fail.
    pub async fn credential_registered_service(
        &self,
        card_ref: &CardRef,
        roles: &[&str],
    ) -> Result<Bootstrap, WyrdTestServerError> {
        let tenant_id = self.data_tenant_id();
        let creator_id = self.ensure_fixture_admin_for(tenant_id).await?;
        let api_key = WyrdApiKey::generate(tenant_id);
        let key_hash = wyrd_auth_issue::hash_secret(api_key.secret.expose_secret());

        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let principal =
            family_account(&mut conn, &card_ref.kind, &card_ref.name, creator_id).await?;
        insert_api_key(
            &mut conn,
            Uuid::now_v7(),
            principal,
            &api_key.prefix,
            &key_hash,
            wyrd_spec::auth::Attribution::direct(PrincipalId::new(creator_id)),
            Some(Duration::from_hours(8760)),
        )
        .await
        .map_err(sql)?;
        for role in roles {
            grant_role(&mut conn, principal, PrincipalTable::ServiceAccount, role).await?;
        }
        conn.commit().await.map_err(sql)?;

        Ok(Bootstrap::Machine {
            id: PrincipalId::new(principal),
            api_key: api_key.secret,
            card_ref: card_ref.clone(),
        })
    }

    /// Provision a second active tenant: seed its row, built-in roles, and
    /// every canonical built-in table.
    ///
    /// The fixture seeds one tenant at boot; the same-issuer-two-tenant
    /// isolation test calls this to stand up tenant B so a subject bound only in
    /// tenant A fails closed in B. Built-in tables are ensured through the same
    /// [`BuiltinTables`] owner tenant provisioning uses, because a tenant seeded
    /// after boot misses startup reconciliation. Returns the new tenant's
    /// isolation key.
    ///
    /// # Errors
    /// Returns an error when the tenant insert, role seed, or built-in table
    /// provisioning fails.
    pub async fn seed_tenant(&self, slug: &str) -> Result<DataTenantId, WyrdTestServerError> {
        let tenant_id = self
            .inner
            .fixture
            .seed_additional_tenant(slug)
            .await
            .map_err(sql)?;
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        seed_builtin_roles_for_tenant(&mut conn, tenant_id)
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        provision_system_principal(&mut conn, Attribution::unresolved())
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        self.ensure_builtin_tables_for_test(tenant_id).await?;
        Ok(tenant_id)
    }

    /// Ensure every canonical built-in table for a tenant seeded after boot.
    ///
    /// Startup reconciliation covers tenants that exist when the server
    /// starts; a tenant seeded later through the Postgres fixture directly
    /// receives its inventory here, through the same [`BuiltinTables`] owner
    /// tenant provisioning uses. Repeating it is a no-op.
    ///
    /// # Errors
    /// Returns an error when the catalog cannot ensure a built-in.
    pub async fn ensure_builtin_tables_for_test(
        &self,
        tenant: DataTenantId,
    ) -> Result<(), WyrdTestServerError> {
        BuiltinTables::new(self.bifrost_catalog())
            .ensure_tenant(tenant, Attribution::unresolved())
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// Return the raw sealed client secret of the tenant's human connection in
    /// `state` (`Active` or `Candidate`).
    ///
    /// Reads the stored column byte-for-byte through a [`TenantConn`], so a
    /// journey can assert ciphertext at rest and which `[kms]` key a rotation
    /// left it under. Returns `None` when no such connection exists or it
    /// stores no secret.
    ///
    /// # Errors
    /// Returns an error when the query fails.
    pub async fn human_connection_secret_ciphertext(
        &self,
        tenant_id: DataTenantId,
        state: &str,
    ) -> Result<Option<Vec<u8>>, WyrdTestServerError> {
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let row = wyrd_sql::queries::auth::human_connection_in_state(&mut conn, state)
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(row.and_then(|row| row.client_secret_enc))
    }

    /// Return the raw `client_secret_enc` ciphertext for a trusted issuer.
    ///
    /// Opens a [`TenantConn`] on the supplied tenant and reads the stored
    /// column byte-for-byte (never text-decoded), so the journey can assert the
    /// `[kms]` envelope holds ciphertext at rest rather than plaintext. Returns
    /// `None` when no issuer with that URL exists for the tenant, and `None`
    /// when the issuer stores no secret (public client).
    ///
    /// # Errors
    /// Returns an error when the query fails.
    pub async fn trusted_issuer_secret_ciphertext(
        &self,
        tenant_id: DataTenantId,
        issuer_url: &str,
    ) -> Result<Option<Vec<u8>>, WyrdTestServerError> {
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let row = trusted_issuer_by_url(&mut conn, issuer_url)
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(row.and_then(|row| row.client_secret_enc))
    }

    /// Trust `issuer_url` as a public workload issuer in the fixture tenant.
    ///
    /// Writes through the production trusted-issuer insert without OIDC
    /// discovery, so a journey can administer workload bindings against an
    /// issuer that need not be reachable. Its JWKS URI is `<issuer>/jwks`, its
    /// audience `wyrd-api`, and it maps `sub` as the subject.
    ///
    /// # Errors
    /// Returns an error when the issuer already exists or the write fails.
    pub async fn seed_workload_issuer(&self, issuer_url: &str) -> Result<(), WyrdTestServerError> {
        let mut conn = self.tenant_conn().await?;
        insert_trusted_issuer(
            &mut conn,
            &TrustedIssuerWrite {
                issuer_url: issuer_url.to_owned(),
                jwks_uri: format!("{issuer_url}/jwks"),
                expected_audience: "wyrd-api".to_owned(),
                client_id: "wyrd-client".to_owned(),
                client_auth: "Public".to_owned(),
                claim_mapping: serde_json::json!({ "subject": "sub" }),
                group_role_map: serde_json::json!({}),
                default_roles: serde_json::json!([]),
                principal_kind: "Workload".to_owned(),
                jwks_ttl_secs: 3600,
                client_secret_enc: None,
            },
        )
        .await
        .map_err(sql)?;
        conn.commit().await.map_err(sql)
    }

    /// Report whether a workload binding is visible under a tenant's RLS scope.
    ///
    /// Opens a [`TenantConn`] bound to `tenant_id` and runs the production
    /// `workload_binding_by_subject` lookup. The same-issuer-two-tenant
    /// isolation test calls this once per tenant to prove storage-level RLS: a
    /// binding authored only in tenant A is `true` under A's connection and
    /// `false` under B's, with no shared filter — two genuinely independent
    /// tenant-scoped reads.
    ///
    /// # Errors
    /// Returns an error when the query fails.
    pub async fn workload_binding_exists(
        &self,
        tenant_id: DataTenantId,
        issuer: &str,
        subject: &str,
        audience: Option<&str>,
    ) -> Result<bool, WyrdTestServerError> {
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let row = workload_binding_by_subject(&mut conn, issuer, subject, audience)
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(row.is_some())
    }

    /// Issue a key for the fixture tenant's administrative principal.
    ///
    /// Mirrors tenant provisioning: the tenant's one `tenant_admin` principal
    /// binds no Card and holds the built-in `admin` Role. It is created on
    /// first use and reused afterwards, and every call issues it one more
    /// credential. This is the key `wyrd setup` hands an operator, so a
    /// journey that authenticates with it exercises the unbound
    /// administrator rather than a Card-bound Service holding `admin`.
    ///
    /// # Errors
    /// Returns an error when SQL writes fail.
    pub async fn tenant_admin_key(&self) -> Result<SecretString, WyrdTestServerError> {
        let tenant_id = self.data_tenant_id();
        let creator_id = self.ensure_fixture_admin_for(tenant_id).await?;
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let principal_id =
            if let Some(existing) = tenant_admin_principal_id(&mut conn).await.map_err(sql)? {
                existing
            } else {
                let created = Uuid::now_v7();
                insert_service_account(
                    &mut conn,
                    created,
                    "tenant_admin",
                    None,
                    "tenant-admin",
                    Some("Tenant administrative principal"),
                    wyrd_spec::auth::Attribution::direct(PrincipalId::new(creator_id)),
                )
                .await
                .map_err(sql)?;
                grant_role(&mut conn, created, PrincipalTable::ServiceAccount, "admin").await?;
                created
            };
        let api_key = WyrdApiKey::generate(tenant_id);
        insert_api_key(
            &mut conn,
            Uuid::now_v7(),
            principal_id,
            &api_key.prefix,
            &wyrd_auth_issue::hash_secret(api_key.secret.expose_secret()),
            wyrd_spec::auth::Attribution::direct(PrincipalId::new(creator_id)),
            None,
        )
        .await
        .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(api_key.secret)
    }

    /// Seed one non-builtin role bundling exactly the requested operations.
    ///
    /// The builtin roles are coarse — `admin` holds the wildcard and no other
    /// builtin grants `bifrost_query:read` at all — so a case that needs an
    /// authenticated caller holding one operation and deliberately lacking
    /// another cannot express that with a builtin name. This seeds the role
    /// through the shared upsert and advances the authorization revision.
    ///
    /// A role is an operation bundle; a binding supplies the scope. Each
    /// permission is stored as its `resource` and `action`, and its scope
    /// becomes a fixture binding: a later bootstrap or [`Self::grant_role`]
    /// binds the role at the scope its permissions share, so seeding
    /// `verifier:run` at one Verifier and bootstrapping a principal with that
    /// role grants exactly that Verifier. Permissions at several scopes are
    /// also seeded as one part role `{name}_scope{n}` per scope, and granting
    /// `name` binds every part at its own scope. [`Self::grant_role_at`]
    /// binds `name`'s whole bundle at any other scope. A raw JSON operation
    /// lets a journey seed one the current schema rejects so the server's own
    /// decode, not this fixture, refuses it.
    ///
    /// # Errors
    ///
    /// Returns an error when the name breaks the role-name rule, the
    /// permissions cannot be serialized or name an unparseable scope, the
    /// name collides with a builtin role, or the tenant write fails.
    pub async fn seed_role<P: serde::Serialize>(
        &self,
        name: &str,
        permissions: &[P],
    ) -> Result<(), WyrdTestServerError> {
        let valid = |role: &str| {
            wyrd_runtime::RoleRef::new(role)
                .map_err(|error| WyrdTestServerError::Io(format!("role {role}: {error}")))
        };
        valid(name)?;
        let mut payload = serde_json::to_value(permissions)
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
        let mut groups = std::collections::BTreeMap::<String, Vec<serde_json::Value>>::new();
        for operation in payload.as_array_mut().into_iter().flatten() {
            let scope = operation
                .as_object_mut()
                .and_then(|fields| fields.remove("scope"))
                .unwrap_or_else(|| serde_json::json!("all"));
            groups
                .entry(scope.to_string())
                .or_default()
                .push(operation.clone());
        }
        let single = groups.len() <= 1;
        let mut bindings = Vec::with_capacity(groups.len().max(1));
        let mut roles = vec![(name.to_owned(), payload.clone())];
        for (index, (scope, operations)) in groups.into_iter().enumerate() {
            let scope: wyrd_spec::auth::PermissionScope = serde_json::from_str(&scope)
                .map_err(|error| WyrdTestServerError::Io(format!("role {name}: {error}")))?;
            let role = if single {
                name.to_owned()
            } else {
                let part = format!("{name}_scope{index}");
                roles.push((part.clone(), serde_json::Value::Array(operations)));
                part
            };
            bindings.push((role, scope));
        }
        if bindings.is_empty() {
            bindings.push((name.to_owned(), wyrd_spec::auth::PermissionScope::All));
        }
        let mut conn = self.tenant_conn().await?;
        for (role, operations) in &roles {
            wyrd_sql::queries::auth::insert_role(
                &mut conn,
                Uuid::new_v5(
                    &wyrd_runtime::builtin_roles::NS_BUILTIN_ROLE,
                    format!("{}:{role}", self.data_tenant_id()).as_bytes(),
                ),
                &valid(role)?,
                operations,
                false,
            )
            .await
            .map_err(sql)?;
        }
        advance_authorization_revision(&mut conn)
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        remember_role_bindings(self.data_tenant_id(), name, bindings);
        Ok(())
    }

    /// Deploy `openai/{model}` Chat Completions as the `openai` deployment
    /// behind a managed `openai-key` credential through the gateway
    /// administration routes, and seed `role` granting gateway invoke on the
    /// `openai` deployment.
    ///
    /// A judge or Agent Prompt naming `openai/{model}` then resolves through
    /// the gateway to the provider root the server was built with, and only a
    /// principal holding `role` may invoke it.
    ///
    /// # Errors
    /// Returns an error when the administrator cannot be bootstrapped, an
    /// administration request is refused, or the role write fails.
    pub async fn deploy_gateway_model_for_test(
        &self,
        model: &str,
        role: &str,
    ) -> Result<(), WyrdTestServerError> {
        let Bootstrap::User { jwt, .. } = self
            .bootstrap_user(&format!("gateway-admin-{}", Uuid::now_v7()), &["admin"])
            .await?
        else {
            return Err(WyrdTestServerError::Io(
                "user bootstrap returned a machine principal".to_owned(),
            ));
        };
        for (route, body) in [
            (
                "provider-credentials/openai-key".to_owned(),
                serde_json::json!({
                    "name": "openai-key",
                    "provider": "openai",
                    "source": { "managed_secret": { "secret": "sk-gateway-upstream" } },
                }),
            ),
            (
                "provider-deployments/openai".to_owned(),
                serde_json::json!({
                    "name": "openai",
                    "models": [model],
                    "adapter": "openai",
                    "auth": { "bearer": { "credential": "openai-key" } },
                    "capabilities": ["chat_completions"],
                }),
            ),
        ] {
            let request = Request::builder()
                .method("PUT")
                .uri(format!(
                    "/v1/tenants/{}/admin/gateway/{route}",
                    self.pg_fixture().tenant_slug()
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
            let response = self.oneshot_authenticated(&jwt, request).await?;
            if !response.status().is_success() {
                return Err(WyrdTestServerError::Io(format!(
                    "{route}: {}",
                    response.status()
                )));
            }
        }
        self.seed_role(
            role,
            &[Permission::gateway_invoke(
                wyrd_spec::auth::GatewayAccess::Deployment {
                    deployment: wyrd_spec::ids::ProviderDeploymentName::new("openai")
                        .map_err(|error| WyrdTestServerError::Io(error.to_string()))?,
                },
            )],
        )
        .await
    }

    /// Grant a role to a bootstrapped principal at the scopes it was seeded
    /// with, tenant-wide for a builtin role.
    ///
    /// # Errors
    /// Returns an error when the role is unknown or SQL fails.
    pub async fn grant_role(
        &self,
        principal: &Bootstrap,
        role: &str,
    ) -> Result<(), WyrdTestServerError> {
        let (id, table) = match principal {
            Bootstrap::User { id, .. } => (id.as_uuid(), PrincipalTable::User),
            Bootstrap::Machine { id, .. } => (id.as_uuid(), PrincipalTable::ServiceAccount),
        };
        let mut conn = self.tenant_conn().await?;
        grant_role(&mut conn, id, table, role).await?;
        conn.commit().await.map_err(sql)
    }

    /// Bind a role to a bootstrapped principal at `scope`, advancing the
    /// tenant's authorization revision.
    ///
    /// # Errors
    /// Returns an error when the role is unknown or SQL fails.
    pub async fn grant_role_at(
        &self,
        principal: &Bootstrap,
        role: &str,
        scope: &wyrd_spec::auth::PermissionScope,
    ) -> Result<(), WyrdTestServerError> {
        let (id, table) = match principal {
            Bootstrap::User { id, .. } => (id.as_uuid(), PrincipalTable::User),
            Bootstrap::Machine { id, .. } => (id.as_uuid(), PrincipalTable::ServiceAccount),
        };
        let mut conn = self.tenant_conn().await?;
        bind_role(&mut conn, id, table, role, scope).await?;
        conn.commit().await.map_err(sql)
    }

    /// Revoke a role, and every part role it was seeded as, from a
    /// bootstrapped principal.
    ///
    /// # Errors
    /// Returns an error when the role is unknown or SQL fails.
    pub async fn revoke_role(
        &self,
        principal: &Bootstrap,
        role: &str,
    ) -> Result<(), WyrdTestServerError> {
        let mut conn = self.tenant_conn().await?;
        let mut role_ids = vec![lookup_role_id(&mut conn, role).await?];
        for (part, _) in seeded_role_bindings(self.data_tenant_id(), role) {
            role_ids.push(lookup_role_id(&mut conn, &part).await?);
        }
        let subject = match principal {
            Bootstrap::User { id, .. } => subject_columns(id.as_uuid(), PrincipalTable::User),
            Bootstrap::Machine { id, .. } => {
                subject_columns(id.as_uuid(), PrincipalTable::ServiceAccount)
            }
        };
        for binding in list_role_bindings(&mut conn).await.map_err(sql)? {
            if role_ids.contains(&binding.role_id) && binding.subject == subject {
                delete_role_binding(&mut conn, binding.id)
                    .await
                    .map_err(sql)?;
            }
        }
        advance_authorization_revision(&mut conn)
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)
    }

    /// Exchange an API key through the real `/auth/token` route.
    ///
    /// # Errors
    /// Returns an error when the HTTP route rejects the key or response parsing fails.
    pub async fn exchange_api_key(
        &self,
        key: &SecretString,
    ) -> Result<String, WyrdTestServerError> {
        self.token(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", key.expose_secret()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .await
    }

    /// Exchange an API key through the real `/auth/token` route for a token
    /// bound to the exact workload root `root`.
    ///
    /// # Errors
    /// Returns an error when the route refuses the key or the root, or response
    /// parsing fails.
    pub async fn exchange_api_key_for_workload(
        &self,
        key: &SecretString,
        root: &CardUid,
    ) -> Result<String, WyrdTestServerError> {
        self.token(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", key.expose_secret()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
            ("workload_uid", root.as_str()),
        ])
        .await
    }

    /// Exchange a bootstrapped machine's API key for a token rooted at its own
    /// fixture Card, the context a delegating actor must carry.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Auth`] when `machine` is a User or its
    /// Card carries no uid, and the errors of
    /// [`Self::exchange_api_key_for_workload`].
    pub async fn exchange_rooted(
        &self,
        machine: &Bootstrap,
    ) -> Result<String, WyrdTestServerError> {
        let (Some(key), Some(root)) = (
            machine.api_key(),
            machine.card_ref().and_then(|card| card.uid.as_ref()),
        ) else {
            return Err(WyrdTestServerError::Auth(
                "a rooted exchange needs a machine with a registered fixture Card".to_owned(),
            ));
        };
        self.exchange_api_key_for_workload(key, root).await
    }

    /// Exchange `subject_jwt` and `actor_jwt` through `/auth/token` for a
    /// token letting the actor act on the subject's behalf at `audience`.
    ///
    /// Server-side tests that need a delegated token without a client use this;
    /// SDK journeys use the client's `on_behalf_of` instead.
    ///
    /// # Errors
    /// Returns an error when the exchange is unavailable, denied, or response
    /// parsing fails.
    pub async fn delegate(
        &self,
        subject_jwt: &str,
        actor_jwt: &str,
        audience: TokenAudience,
    ) -> Result<String, WyrdTestServerError> {
        let access_token = "urn:ietf:params:oauth:token-type:access_token";
        self.token(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", subject_jwt),
            ("subject_token_type", access_token),
            ("actor_token", actor_jwt),
            ("actor_token_type", access_token),
            ("audience", audience.as_str()),
        ])
        .await
    }

    /// POST the form `params` to the real `/auth/token` route and return the
    /// issued access token.
    ///
    /// # Errors
    /// Returns an error when the route refuses the grant or response parsing
    /// fails.
    async fn token(&self, params: &[(&str, &str)]) -> Result<String, WyrdTestServerError> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params)
            .finish();
        let response = self
            .raw_call(
                Request::builder()
                    .method("POST")
                    .uri("/auth/token")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .map_err(|error| WyrdTestServerError::Io(error.to_string()))?,
            )
            .await?;
        let token = parse_success::<TokenResponse>(response).await?;
        Ok(token.access_token.expose().to_owned())
    }

    /// Register `card_ref` and seed its family's runtime Service account.
    ///
    /// Registration creates no principal, so a scheduling or federation
    /// journey needs the family's unique runtime account explicitly: the
    /// account restricted to `card_ref`'s kind and name is reused or created
    /// and granted `roles`. The Card is registered under `card_ref`'s uid, or a
    /// fresh one when it has none.
    ///
    /// # Errors
    /// Returns an error when the card kind is not Service, or SQL fails.
    pub async fn seed_card_principal(
        &self,
        card_ref: &CardRef,
        roles: &[&str],
    ) -> Result<PrincipalId, WyrdTestServerError> {
        self.seed_card_principal_in_tenant(self.data_tenant_id(), card_ref, roles)
            .await
    }

    /// Register `card_ref` and seed its family runtime account in `tenant_id`.
    ///
    /// The tenant-scoped analogue of [`Self::seed_card_principal`].
    /// Multi-tenant isolation tests use this to seed a bound workload only in
    /// tenant A.
    ///
    /// # Errors
    /// Returns an error when the card kind is not Service, or SQL fails.
    ///
    /// # Panics
    ///
    /// Panics if a generated UUIDv7 fails `CardUid` validation.
    pub async fn seed_card_principal_in_tenant(
        &self,
        tenant_id: DataTenantId,
        card_ref: &CardRef,
        roles: &[&str],
    ) -> Result<PrincipalId, WyrdTestServerError> {
        let creator_id = self.ensure_fixture_admin_for(tenant_id).await?;
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        let registered = CardRef {
            uid: Some(card_ref.uid.clone().unwrap_or_else(|| {
                CardUid::new(Uuid::now_v7().to_string())
                    .expect("generated UUIDv7 is a valid CardUid")
            })),
            ..card_ref.clone()
        };
        seed_machine_card(&mut conn, &registered, creator_id).await?;
        let principal_id =
            family_account(&mut conn, &card_ref.kind, &card_ref.name, creator_id).await?;
        for role in roles {
            grant_role(
                &mut conn,
                principal_id,
                PrincipalTable::ServiceAccount,
                role,
            )
            .await?;
        }
        conn.commit().await.map_err(sql)?;
        Ok(PrincipalId::new(principal_id))
    }

    /// Insert an unrestricted machine account, a fixture Card of `card_kind`
    /// it may select as its root, its roles, and one API key in the server's
    /// default tenant.
    ///
    /// The default-tenant analogue of [`Self::bootstrap_machine_in_tenant`].
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError`] when the tenant's fixture administrator
    /// cannot be ensured, the Card reference is not valid for the kind, or any
    /// of the inserts fail.
    async fn bootstrap_machine(
        &self,
        name: &str,
        roles: &[&str],
        card_kind: CardKind,
    ) -> Result<Bootstrap, WyrdTestServerError> {
        self.bootstrap_machine_in_tenant(self.data_tenant_id(), name, roles, card_kind)
            .await
    }

    /// Insert an unrestricted machine account, a fixture Card it may select as
    /// its root, its roles, and one API key in the named tenant, returning the
    /// material a journey needs to act as it.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError`] when the tenant's fixture administrator
    /// cannot be ensured, the Card reference is not valid for the kind, or any
    /// of the inserts fail.
    async fn bootstrap_machine_in_tenant(
        &self,
        tenant_id: DataTenantId,
        name: &str,
        roles: &[&str],
        card_kind: CardKind,
    ) -> Result<Bootstrap, WyrdTestServerError> {
        let card_ref = card_ref(card_kind, name)?;
        self.mint_machine_principal(tenant_id, name, roles, card_ref)
            .await
    }

    /// Mint a machine principal, its backing fixture Card row, and an API key.
    ///
    /// Both machine bootstrap routes share this body: each invents a minimal
    /// registry row for the principal it mints, so the minted card-ref scope is
    /// that bare root. A writer that must carry a real registered spec's scope
    /// uses [`Self::credential_registered_service`] instead.
    ///
    /// # Errors
    /// Returns an error when SQL writes or API-key hashing fail.
    async fn mint_machine_principal(
        &self,
        tenant_id: DataTenantId,
        name: &str,
        roles: &[&str],
        card_ref: CardRef,
    ) -> Result<Bootstrap, WyrdTestServerError> {
        let principal_id = Uuid::now_v7();
        let creator_id = self.ensure_fixture_admin_for(tenant_id).await?;
        let api_key = WyrdApiKey::generate(tenant_id);
        let key_hash = wyrd_auth_issue::hash_secret(api_key.secret.expose_secret());

        let mut conn = self.tenant_conn_for(tenant_id).await?;
        seed_machine_card(&mut conn, &card_ref, creator_id).await?;
        insert_service_account(
            &mut conn,
            principal_id,
            "service",
            None,
            name,
            None,
            wyrd_spec::auth::Attribution::direct(PrincipalId::new(creator_id)),
        )
        .await
        .map_err(sql)?;
        insert_api_key(
            &mut conn,
            Uuid::now_v7(),
            principal_id,
            &api_key.prefix,
            &key_hash,
            wyrd_spec::auth::Attribution::direct(PrincipalId::new(creator_id)),
            Some(std::time::Duration::from_hours(8760)),
        )
        .await
        .map_err(sql)?;
        for role in roles {
            grant_role(
                &mut conn,
                principal_id,
                PrincipalTable::ServiceAccount,
                role,
            )
            .await?;
        }
        conn.commit().await.map_err(sql)?;

        Ok(Bootstrap::Machine {
            id: PrincipalId::new(principal_id),
            api_key: api_key.secret,
            card_ref,
        })
    }

    async fn ensure_fixture_admin_for(
        &self,
        tenant_id: DataTenantId,
    ) -> Result<Uuid, WyrdTestServerError> {
        let id = fixture_admin_id(tenant_id);
        let email = format!("fixture-admin-{}@test.wyrd", id.simple());
        let mut conn = self.tenant_conn_for(tenant_id).await?;
        insert_user(&mut conn, id, Some(&email), "password", None)
            .await
            .or_else(|error| {
                if is_unique_violation(&error) {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;
        Ok(id)
    }

    async fn tenant_conn(&self) -> Result<TenantConn<'_>, WyrdTestServerError> {
        self.inner.fixture.tenant_conn().await.map_err(sql)
    }

    /// Open a tenant-scoped transaction bound to an explicit tenant.
    ///
    /// The RLS handle the isolation test drives directly: two distinct calls
    /// yield two independent [`TenantConn`]s scoped to different
    /// `data_tenant_id`s on the shared tenant pool.
    ///
    /// # Errors
    /// Returns an error when acquiring or binding the transaction fails.
    pub async fn tenant_conn_for(
        &self,
        tenant_id: DataTenantId,
    ) -> Result<TenantConn<'_>, WyrdTestServerError> {
        self.inner
            .fixture
            .tenant_conn_for(tenant_id)
            .await
            .map_err(sql)
    }

    /// Backdates every recorded snapshot supersession of one tenant by `age`.
    ///
    /// Snapshot retention is measured in `PostgreSQL` time from Forge's first
    /// observation of a replaced snapshot, which a journey cannot advance;
    /// moving the recorded observation back is the equivalent. Runs on the
    /// fixture superuser because the table is tenant-scoped under RLS.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the update fails.
    pub async fn age_snapshot_supersessions_for_test(
        &self,
        tenant: DataTenantId,
        age: Duration,
    ) -> Result<(), WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        let millis = i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
        sqlx::query(
            "UPDATE vala.forge_snapshot_supersessions \
                SET observed_at = observed_at - $2 * interval '1 millisecond' \
              WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .bind(millis)
        .execute(&pool)
        .await
        .map_err(sql)?;
        Ok(())
    }

    /// Moves every usage pricing revision of `tenant` back `months` UTC
    /// calendar months.
    ///
    /// A pricing write applies from the next UTC month, which a journey
    /// cannot wait for; moving the scheduled start back is the equivalent of
    /// the operator having written it `months` months earlier, so the
    /// journey can read a month that revision prices. Runs on the fixture
    /// superuser in an operator session, because only operators change
    /// pricing.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the update fails.
    pub async fn backdate_usage_pricing_for_test(
        &self,
        tenant: DataTenantId,
        months: u32,
    ) -> Result<(), WyrdTestServerError> {
        self.operator_sql_for_test(
            sqlx::query(
                "UPDATE wyrd.usage_pricing_revisions \
                    SET effective_from = ((effective_from AT TIME ZONE 'UTC') \
                        - make_interval(months => $2)) AT TIME ZONE 'UTC' \
                  WHERE data_tenant_id = $1",
            )
            .bind(tenant.as_uuid())
            .bind(i32::try_from(months).unwrap_or(i32::MAX)),
        )
        .await
    }

    /// Moves `tenant`'s proven storage history back to start at `from`, a UTC
    /// hour, as if a baseline had been set then and nothing published since.
    ///
    /// Storage time accrues only for closed hours after a baseline, which a
    /// journey cannot wait for. The hours themselves are still reduced and
    /// published by the production worker from the recorded effects.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the update fails.
    pub async fn backdate_storage_coverage_for_test(
        &self,
        tenant: DataTenantId,
        from: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), WyrdTestServerError> {
        self.operator_sql_for_test(
            sqlx::query(
                "INSERT INTO wyrd.storage_coverage \
                        (data_tenant_id, covered_from, verified_through, facts_seen_through, \
                         uncertain_from, uncertain_at) \
                 VALUES ($1, $2, $2, statement_timestamp(), NULL, NULL) \
                 ON CONFLICT (data_tenant_id) DO UPDATE SET \
                     covered_from = EXCLUDED.covered_from, \
                     verified_through = EXCLUDED.verified_through, \
                     facts_seen_through = EXCLUDED.facts_seen_through, \
                     uncertain_from = NULL, uncertain_at = NULL",
            )
            .bind(tenant.as_uuid())
            .bind(from),
        )
        .await
    }

    /// Registers another server that last proved its storage record at
    /// `since` and then stopped without closing, as a crashed replica does.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the insert fails.
    pub async fn lose_storage_producer_for_test(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), WyrdTestServerError> {
        self.operator_sql_for_test(
            sqlx::query(
                "INSERT INTO wyrd.storage_producers \
                        (producer_id, registered_at, covered_through, seen_at) \
                 VALUES ($1, $2, $2, $2)",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(since),
        )
        .await
    }

    /// Ages every tenant's last storage pass past the window in which a pass
    /// looks again for facts the one before it already saw.
    ///
    /// Passes run hourly, so production leaves that window between two of
    /// them; a journey that runs several at once does not, and each would
    /// reopen the hours of the same late fact.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the update fails.
    pub async fn age_storage_pass_for_test(&self) -> Result<(), WyrdTestServerError> {
        self.operator_sql_for_test(sqlx::query(
            "UPDATE wyrd.storage_coverage \
                SET facts_seen_through = facts_seen_through + interval '10 minutes'",
        ))
        .await
    }

    /// Moves every registered producer's proven watermark forward to
    /// `through`, so a journey can meter the current hour without waiting
    /// for it to close. Coverage reports never move it back.
    ///
    /// # Errors
    /// Returns a harness SQL error when the superuser pool or the update fails.
    pub async fn close_storage_hour_for_test(
        &self,
        through: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), WyrdTestServerError> {
        self.operator_sql_for_test(
            sqlx::query("UPDATE wyrd.storage_producers SET covered_through = $1").bind(through),
        )
        .await
    }

    /// Runs one statement on the fixture superuser in an operator session.
    ///
    /// # Errors
    /// Returns a harness SQL error when the pool or the statement fails.
    async fn operator_sql_for_test(
        &self,
        statement: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> Result<(), WyrdTestServerError> {
        let pool = self.inner.fixture.superuser_pool().map_err(sql)?;
        let mut tx = pool.begin().await.map_err(sql)?;
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *tx)
            .await
            .map_err(sql)?;
        statement.execute(&mut *tx).await.map_err(sql)?;
        tx.commit().await.map_err(sql)
    }

    /// Return the durable Scribe WAL root this fixture composed the server with.
    ///
    /// Durability assertions replay the WAL directly rather than trusting an
    /// in-memory acknowledgement, so they need the same root `compose_bifrost`
    /// was handed. Returns `None` for a target that composes no Scribe role.
    #[must_use]
    pub fn scribe_wal_root_for_test(&self) -> Option<&std::path::Path> {
        Some(self.inner.bifrost_data_root.wal())
    }

    /// The `[kms]` configuration this server booted with.
    #[must_use]
    pub fn kms_config_for_test(&self) -> &KmsConfig {
        &self.inner.kms
    }

    /// Directory of the generated owner-only `[kms]` key files, or `None`
    /// when the builder supplied its own configuration.
    #[must_use]
    pub fn kms_dir_for_test(&self) -> Option<&Path> {
        self.inner.kms_dir.as_deref().map(TempDir::path)
    }

    /// Give `builder` this server's `[kms]` and public origin unless it
    /// names its own, so a restart or replica opens what this server sealed
    /// and serves the same deployment origin. A GitHub App server keeps its
    /// own listener origin.
    fn inherit_deployment(&self, builder: &mut WyrdTestServerBuilder) {
        if builder.kms.is_none() {
            builder.kms = Some(self.inner.kms.clone());
            builder.kms_dir.clone_from(&self.inner.kms_dir);
        }
        // A GitHub App server's origin is its own listener, which the mock
        // redirects back to, so it never inherits another one.
        if builder.public_url.is_none() && builder.github.is_none() {
            builder.public_url = Some(self.public_origin());
        }
    }

    async fn raw_call(
        &self,
        mut req: Request<Body>,
    ) -> Result<Response<Body>, WyrdTestServerError> {
        // A request that names its own peer keeps it, so a test can drive a
        // per-source limit; every other request comes from loopback.
        if req
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .is_none()
        {
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    0,
                )));
        }
        self.inner
            .router
            .clone()
            .oneshot(req)
            .await
            .map_err(|error| WyrdTestServerError::Io(error.to_string()))
    }

    /// The local directory this server created for its Card storage, so a
    /// test can make storage fail after registration and then restore it.
    ///
    /// `None` when the builder was given storage settings or a handle.
    #[must_use]
    pub fn local_storage_root(&self) -> Option<&std::path::Path> {
        self.inner.storage_root.as_deref().map(TempDir::path)
    }

    /// Return the Postgres fixture for direct SQL access in tests.
    #[must_use]
    pub fn pg_fixture(&self) -> &PgFixture {
        &self.inner.fixture
    }

    /// Open the verification fixture of this server's fixture tenant.
    ///
    /// Language test servers reach the test-only verification controls, such
    /// as making a binding due or retiring a fitted profile, through this
    /// one owner instead of restating its SQL.
    ///
    /// # Errors
    /// Returns [`VerificationFixtureError`] when the tenant cannot be
    /// provisioned.
    pub async fn verification_fixture(
        &self,
    ) -> Result<VerificationFixture, VerificationFixtureError> {
        VerificationFixture::provision(&self.inner.state, self.inner.fixture.data_tenant_id()).await
    }

    /// Wait until the fixture tenant's Drift Verifier `verifier` has a ready
    /// fitted baseline.
    ///
    /// Reads the baseline through [`DriftBaselineQueue::status`], the same
    /// owner that projects `card.status.verification.baseline` on a Card
    /// read, so readiness here is readiness a client observes. Polls until the
    /// state is `ready`; a `failed` state is not final while the fitter still
    /// retries it, so it is waited through rather than returned early.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::BaselineNotReady`] carrying the last
    /// observed status when `timeout` elapses first, and
    /// [`WyrdTestServerError::Sql`] when the status read fails.
    pub async fn wait_for_baseline(
        &self,
        verifier: &CardUid,
        timeout: Duration,
    ) -> Result<(), WyrdTestServerError> {
        let deadline = Instant::now() + timeout;
        let sql = |error: &dyn std::fmt::Display| WyrdTestServerError::Sql(error.to_string());
        loop {
            let mut conn = self
                .inner
                .state
                .postgres
                .wyrd()
                .tenant_conn(self.data_tenant_id())
                .await
                .map_err(|error| sql(&error))?;
            let last = DriftBaselineQueue::default()
                .status(&mut conn, verifier)
                .await
                .map_err(|error| sql(&error))?;
            conn.rollback().await.map_err(|error| sql(&error))?;
            if last
                .as_ref()
                .is_some_and(|status| status.state == DriftBaselineState::Ready)
            {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WyrdTestServerError::BaselineNotReady {
                    verifier: verifier.clone(),
                    timeout,
                    last: last.map(Box::new),
                });
            }
            tokio::time::sleep(BASELINE_POLL_INTERVAL.min(deadline - now)).await;
        }
    }

    /// Bring binding `binding`'s schedule cursor to database time, so the
    /// verification runtime schedules its next occurrence now.
    ///
    /// Delegates to [`VerificationFixture::make_binding_due`]; the real
    /// scheduler still claims, runs, and settles the occurrence.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Sql`] when the fixture tenant cannot be
    /// opened or the cursor update fails.
    pub async fn make_binding_due(&self, binding: BindingId) -> Result<(), WyrdTestServerError> {
        self.verification_fixture()
            .await
            .map_err(|error| WyrdTestServerError::Sql(error.to_string()))?
            .make_binding_due(binding)
            .await
            .map_err(|error| WyrdTestServerError::Sql(error.to_string()))
    }

    /// Store the active workspace notification destination `name` sending
    /// `channel`, for a journey that binds to one.
    ///
    /// Delegates to [`VerificationFixture::destination`].
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Sql`] when the fixture tenant cannot be
    /// opened or the destination is refused.
    pub async fn seed_destination(
        &self,
        name: &str,
        channel: &serde_json::Value,
    ) -> Result<wyrd_spec::ids::DestinationId, WyrdTestServerError> {
        let failed = |error: VerificationFixtureError| WyrdTestServerError::Sql(error.to_string());
        Ok(self
            .verification_fixture()
            .await
            .map_err(failed)?
            .destination(name, channel)
            .await
            .map_err(failed)?
            .destination_id)
    }

    /// Remove settled `execution`'s scheduling row once it is published, so a
    /// journey reads the execution from its retained records alone.
    ///
    /// Delegates to [`VerificationFixture::remove_settled_execution_row`];
    /// no production owner removes these rows yet, so this stands in for
    /// cleanup of terminal coordination state.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Flush`] as
    /// [`Self::await_executions_published`] does, and
    /// [`WyrdTestServerError::Sql`] when the fixture tenant cannot be
    /// opened, the execution has no settled row, or the delete fails.
    pub async fn remove_settled_execution_row(
        &self,
        execution: wyrd_spec::ids::ExecutionId,
    ) -> Result<(), WyrdTestServerError> {
        self.await_executions_published().await?;
        self.verification_fixture()
            .await
            .map_err(|error| WyrdTestServerError::Sql(error.to_string()))?
            .remove_settled_execution_row(execution)
            .await
            .map_err(|error| WyrdTestServerError::Sql(error.to_string()))
    }

    /// Admit one execution of a fresh Drift Verifier named `name` and hold it
    /// unfinished with four accepted publications, so a language journey can
    /// read successful publications through its public SDK without a
    /// production upload route.
    ///
    /// Delegates to [`VerificationFixture::submit`] and
    /// [`VerificationFixture::publish`]: attempt 1 of step `review` publishes
    /// JSON `verdict` `{"ok": true}` and JSON `nothing` `null`; attempt 1 of
    /// step `draft` publishes file `report` (`# Report` and a newline) and
    /// directory `tree` (`a.md` = `alpha`, `nested/b.md` = `beta`). The execution stays
    /// leased and running. Returns the execution and its Verifier Card UID.
    ///
    /// Only for a server built without the verification runtime, which would
    /// race the fixture for the claim.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Sql`] when the tenant cannot be
    /// provisioned, `name` is not a Card name, or the submission or a
    /// publication is refused.
    pub async fn hold_publications(
        &self,
        name: &str,
    ) -> Result<(wyrd_spec::ids::ExecutionId, CardUid), WyrdTestServerError> {
        use crate::verification::Published;
        let sql = |error: VerificationFixtureError| WyrdTestServerError::Sql(error.to_string());
        let fixture = self.verification_fixture().await.map_err(sql)?;
        let (subject, _) = fixture
            .service(&format!("{name}-subject"))
            .await
            .map_err(sql)?;
        let verifier = fixture.drift_verifier(name).await.map_err(sql)?;
        fixture
            .submit(&verifier, &subject, std::collections::BTreeMap::new())
            .await
            .map_err(sql)?;
        let tree = vec![
            ("a.md".to_owned(), b"alpha".to_vec()),
            ("nested/b.md".to_owned(), b"beta".to_vec()),
        ];
        let execution = fixture
            .publish(
                &self.inner.state,
                &[
                    (
                        "review",
                        "verdict",
                        Published::Json(serde_json::json!({"ok": true})),
                    ),
                    (
                        "review",
                        "nothing",
                        Published::Json(serde_json::Value::Null),
                    ),
                    ("draft", "report", Published::File(b"# Report\n".to_vec())),
                    ("draft", "tree", Published::Directory(tree)),
                ],
            )
            .await
            .map_err(sql)?;
        Ok((execution, verifier))
    }

    /// Cancel and drain a partially started bound server while preserving the
    /// startup error that caused rollback.
    async fn rollback_bound_startup(
        &mut self,
        primary: WyrdTestServerError,
    ) -> WyrdTestServerError {
        if let Err(error) = self.settle_lifecycle(TEARDOWN_BUDGET).await {
            tracing::warn!(?error, "bound test server failed during startup rollback");
        }
        primary
    }

    /// Bind an already-constructed server to OS-assigned HTTP and gRPC ports.
    pub(crate) async fn bind(mut self) -> Result<WyrdTestServer, WyrdTestServerError> {
        // Reuse the production composition's shutdown token so the harness
        // drives the exact same immutable Bifrost owner as mounted routes.
        let state = self.inner.state.clone();
        let shutdown_token = state.shutdown_token.clone();

        // Ephemeral ports, metrics off (the recorder is a process-global
        // singleton that must not be installed per-test), reflection off.
        let loopback = "127.0.0.1:0"
            .parse()
            .expect("static loopback socket addr is valid");
        let (http_bind, grpc_bind) = self.requested_bind.unwrap_or((loopback, loopback));
        let mut config = WyrdServerConfig::clone(&self.config);
        config.http.bind = http_bind;
        config.grpc.bind = grpc_bind;
        // Peer mode only when a test supplied a cluster identity; the default
        // server runs its Bifrost roles in-process with no private listener.
        if let Some(peer_tls) = &self.peer_tls {
            let bind = self
                .peer_bind
                .expect("peer bind is reserved during composition");
            config.bifrost.peer.bind = bind;
            config.bifrost.peer.address = Some(bind.to_string());
            config.bifrost.peer.tls_dir = Some(peer_tls.dir.clone());
        }

        let workers = std::mem::take(
            self.workers
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let server = workers.into_iter().fold(
            WyrdServer::new(config, state)
                .map_err(|e| WyrdTestServerError::Start(e.to_string()))?,
            |server, (name, worker)| server.spawn_worker(name, worker),
        );
        let server = if let Some(gate) = self.inner.request_gate.clone() {
            server.wrap_http_for_test(|router| {
                router.layer(axum::middleware::from_fn(move |request, next| {
                    let gate = Arc::clone(&gate);
                    gate.middleware(request, next)
                }))
            })
        } else {
            server
        };
        let server = if let Some(dispatch) = self.public_dispatch {
            server.with_public_dispatch_for_test(dispatch)
        } else {
            server
        };
        let bound = server
            .bind(ServeMode::Both)
            .await
            .map_err(|e| WyrdTestServerError::Bind(format!("{e:?}")))?;

        // The Forge maintenance target opens no public listener: it runs the
        // production serving owner's scheduler, worker, and peer listener only.
        if self.forge_process_role() == ServerTarget::BifrostMaintenance {
            let serve_handle = wyrd_runtime::runtime().spawn(async move { bound.run().await });
            self.shutdown_token = Some(shutdown_token);
            self.serve_handle = Some(serve_handle);
            self.mode = Mode::InProcess;
            return Ok(self);
        }

        let addr = bound
            .http_addr()
            .ok_or_else(|| WyrdTestServerError::Bind("no HTTP address bound".to_owned()))?;
        let grpc_addr = bound
            .grpc_addr()
            .ok_or_else(|| WyrdTestServerError::Bind("no gRPC address bound".to_owned()))?;
        let scheme = if self.config.http.tls_dir.is_some() {
            "https"
        } else {
            "http"
        };
        let base_url = format!("{scheme}://{addr}");

        let serve_handle: JoinHandle<Result<BifrostShutdownReport, wyrd_server::BootExit>> =
            if let Some(aborted) = self.stalled_drain_for_test.take() {
                wyrd_runtime::runtime().spawn(async move {
                    struct AbortObservation(Arc<AtomicBool>);

                    impl Drop for AbortObservation {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::SeqCst);
                        }
                    }

                    let _observation = AbortObservation(aborted);
                    let _report = bound.run().await;
                    std::future::pending::<()>().await;
                    // Invariant: `pending()` never resolves, so this arm only ever
                    // leaves the future by abort. Fabricating a `BifrostShutdownReport`
                    // here would compile silently and hand a future teardown assertion
                    // a drain outcome that no drain produced.
                    unreachable!("stalled-drain serve task never completes; it is only aborted")
                })
            } else if self.serve_task_panic_for_test {
                // Serves normally so bound startup reaches readiness, then panics on
                // the serve stack once the production drain returns.
                wyrd_runtime::runtime().spawn(async move {
                    let _report = bound.run().await;
                    panic!("test-injected serve-task panic after drain");
                })
            } else {
                wyrd_runtime::runtime().spawn(async move { bound.run().await })
            };

        self.shutdown_token = Some(shutdown_token);
        self.serve_handle = Some(serve_handle);
        self.mode = Mode::Bound {
            addr,
            base_url: base_url.clone(),
            grpc_addr,
            scheme,
        };

        if self.readiness_failure {
            return Err(self
                .rollback_bound_startup(WyrdTestServerError::Bind(
                    "test-injected readiness failure".to_owned(),
                ))
                .await);
        }
        if let Err(error) = wait_for_ready(addr, self.server_tls.as_ref(), &self.inner.state).await
        {
            return Err(self.rollback_bound_startup(error).await);
        }

        Ok(self)
    }
}

impl Drop for WyrdTestServer {
    /// Settle every lifecycle owner before the fields, and thus the fixture, drop.
    ///
    /// Runs [`WyrdTestServer::settle_lifecycle`] on a scoped thread driving the
    /// shared Wyrd runtime and joins it, so the serve task and Bifrost roles are
    /// drained or aborted before the runtime owners and the fixture database
    /// are released in field order. Off a Tokio runtime the graceful
    /// [`TEARDOWN_BUDGET`] applies. On an active runtime the dropping thread
    /// cannot make progress while it blocks, so the budget is zero and the
    /// owners are aborted and joined directly.
    fn drop(&mut self) {
        if self.serve_handle.is_none() && self.bifrost_settled {
            return;
        }
        let budget = if tokio::runtime::Handle::try_current().is_ok() {
            tracing::warn!(
                "WyrdTestServer dropped on an active Tokio runtime without explicit \
                 shutdown(); aborting its lifecycle owners. Prefer `srv.shutdown().await` \
                 in async tests."
            );
            Duration::ZERO
        } else {
            TEARDOWN_BUDGET
        };
        let settled = std::thread::scope(|scope| {
            scope
                .spawn(|| wyrd_runtime::runtime().block_on(self.settle_lifecycle(budget)))
                .join()
        });
        match settled {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(?error, "test server teardown reported a failure"),
            Err(_) => tracing::warn!("test server teardown thread panicked"),
        }
    }
}

impl WyrdTestServerBuilder {
    /// Selects an explicit role heartbeat cadence for this test server only.
    #[must_use]
    pub fn with_role_timing_for_test(mut self, timing: RoleTiming) -> Self {
        self.role_timing = Some(timing);
        self
    }

    /// Select the production Forge process role for this fixture.
    #[must_use]
    pub fn with_forge_process_role_for_test(mut self, role: ServerTarget) -> Self {
        self.forge_process_role = role;
        self
    }

    /// Observe successful completions from the production Forge worker.
    #[must_use]
    pub fn with_forge_completion_observer_for_test(
        mut self,
        observer: ForgeWorkerCompletionObserver,
    ) -> Self {
        self.forge_completion_observer = Some(observer);
        self
    }

    /// Replace the Forge catalog with a deterministic test wrapper.
    #[must_use]
    pub fn with_forge_catalog_for_test(mut self, catalog: Arc<dyn iceberg::Catalog>) -> Self {
        self.forge_catalog = Some(catalog);
        self
    }

    /// Use one complete validated Forge configuration for this fixture.
    #[must_use]
    pub fn with_forge_config_for_test(mut self, config: ForgeConfig) -> Self {
        self.forge_config = Some(config);
        self
    }

    /// Compose the server without a token verifier.
    ///
    /// Models a server whose auth backend is not yet configured — the state a
    /// deployment occupies between process start and verifier provisioning.
    /// Every `/v1` request must then answer `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE`
    /// rather than 401 or 500, so callers back off instead of treating the
    /// window as a credential failure.
    #[must_use]
    pub fn without_token_verifier_for_test(mut self) -> Self {
        self.omit_token_verifier = true;
        self
    }

    /// Apply a non-default edge limit profile to the composed `AppState`.
    ///
    /// Edge behaviour that only manifests at a boundary — a body-size refusal,
    /// a request timeout, a concurrency cap — is unreachable at the production
    /// defaults inside a test. This knob sets `WyrdServerConfig.limits`, which
    /// [`AppState::start`] reads exactly as production does, so the router
    /// under test is the composed production router with one value changed.
    #[must_use]
    pub fn with_limits_for_test(mut self, limits: wyrd_server_foundation::LimitsConfig) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Dispatch gateway calls over HTTP with built-in adapters at `endpoints`.
    ///
    /// Default off: an ordinary test server's gateway admits and accounts calls
    /// but reaches no provider. Journeys that prove public ingress against
    /// local mock upstreams opt in here. The engine is the production
    /// composition, with the non-production endpoint policy so loopback mocks
    /// are reachable and the fixed operator credential bindings as its only
    /// credential sources.
    #[must_use]
    pub fn with_gateway_endpoints_for_test(mut self, endpoints: BuiltinEndpoints) -> Self {
        self.gateway_endpoints = Some(endpoints);
        self
    }

    /// Send Slack and PagerDuty notifications to local mock providers.
    ///
    /// Notification tests and dispatched reactions share the endpoints, as
    /// they share the delivery owner in production.
    #[must_use]
    pub fn with_provider_endpoints_for_test(mut self, endpoints: ProviderEndpoints) -> Self {
        self.provider_endpoints = Some(endpoints);
        self
    }

    /// Dispatch gateway calls over HTTP with every built-in adapter rooted at
    /// one local mock upstream `root`.
    ///
    /// `OpenAI` is served under `root`'s `/v1` segment; Anthropic, Gemini,
    /// Vertex, and Jev at `root` itself, where each provider's native paths
    /// begin.
    /// Delegates to [`Self::with_gateway_endpoints_for_test`]. Verifier judges
    /// call the gateway too, so a language journey roots every model path at
    /// one local mock.
    #[must_use]
    pub fn with_gateway_provider_root_for_test(self, root: Url) -> Self {
        let mut openai = root.clone();
        openai.set_path("/v1");
        self.with_gateway_endpoints_for_test(BuiltinEndpoints {
            openai: Some(openai),
            anthropic: Some(root.clone()),
            gemini: Some(root.clone()),
            vertex: Some(root.clone()),
            jev: Some(root),
        })
    }

    /// Dispatch gateway calls over HTTP with every built-in adapter targeting
    /// its real provider endpoint.
    ///
    /// Only the opt-in live provider smoke lane asks for this: an ordinary
    /// journey roots the adapters at a local mock with
    /// [`Self::with_gateway_provider_root_for_test`] and never reaches a real
    /// provider. Delegates to [`Self::with_gateway_endpoints_for_test`] with
    /// no overrides, so each adapter keeps its production base URL.
    #[must_use]
    pub fn with_live_gateway_providers_for_test(mut self) -> Self {
        if self.gateway_price_catalog.is_none() {
            self.gateway_price_catalog = Some(Box::new(
                wyrd_server_gateway::GatewayPriceCatalogConfig::default(),
            ));
        }
        self.with_gateway_endpoints_for_test(BuiltinEndpoints::default())
    }

    /// Resolve the declared test Vault backend against `address`, reading its
    /// token from the environment variable `token_variable`.
    ///
    /// Default off: the backend is declared at an unreachable address so a
    /// server that never resolves a Vault credential still boots with a
    /// complete, validated configuration, and an unconfigured journey proves
    /// the unreachable outcome without any override. The ExternalSecret
    /// journey points it at a real `vault server -dev` listener instead, which
    /// is the only way to prove the KV v2 read contract end to end. Selecting
    /// the token variable lets one journey boot a second server against a
    /// denied token without mutating the process environment.
    #[must_use]
    pub fn with_gateway_vault_backend_for_test(
        mut self,
        address: Url,
        token_variable: &str,
    ) -> Self {
        self.gateway_vault_backend = Some((address, token_variable.to_owned()));
        self
    }

    /// Refresh the gateway's price catalog from `url`, such as a local mock
    /// serving a genai-prices document, every second, so a journey sees a
    /// changed document activate without waiting for the hourly default.
    ///
    /// Default off: the refresh targets an unreachable local address, so a
    /// server boots without any catalog revision, its status reports the
    /// failed fetch, and no test ever reaches the public catalog.
    #[must_use]
    pub fn with_gateway_price_catalog_for_test(mut self, url: Url) -> Self {
        self.gateway_price_catalog =
            Some(Box::new(wyrd_server_gateway::GatewayPriceCatalogConfig {
                url,
                refresh_interval_seconds: std::num::NonZeroU64::MIN,
            }));
        self
    }

    /// Configure the deployment's GitHub App against `mock`, with this
    /// server's bound address as its public URL.
    ///
    /// Without it the server has no GitHub App, as when an operator configures
    /// none. The server must start bound so GitHub can redirect to it.
    #[must_use]
    pub fn with_github_app_for_test(mut self, mock: &crate::github::GithubAppMock) -> Self {
        self.github = Some(mock.clone());
        self
    }

    /// Configure the deployment's billing authority as `simulator`; without it
    /// the server sells no plans, as an ordinary install.
    #[must_use]
    pub fn with_billing_for_test(mut self, simulator: &crate::billing::BillingSimulator) -> Self {
        self.billing = Some(simulator.clone());
        self
    }

    /// Keep deletion decisions in the local directory `journal`, apart from the
    /// deployment's own storage, and state how long its backups keep data.
    #[must_use]
    pub fn with_deletion_journal_for_test(mut self, journal: &Path, backup_days: u32) -> Self {
        self.deletion = wyrd_server::config::DeletionConfig {
            journal_url: Some(format!("file://{}", journal.display())),
            backup_retention_days: Some(backup_days),
        };
        self
    }

    /// Point the server's shared social sign-in at controlled local providers.
    ///
    /// Without it the server talks to the real providers, as in production.
    #[must_use]
    pub fn with_social_endpoints_for_test(
        mut self,
        social: wyrd_server::config::SocialConfig,
    ) -> Self {
        self.social = Some(social);
        self
    }

    /// Serve under `url` as the deployment's public origin, as
    /// `WYRD_PUBLIC_URL` does, whatever address the listener binds.
    #[must_use]
    pub fn with_public_url_for_test(mut self, url: &str) -> Self {
        self.public_url = Some(url.to_owned());
        self
    }

    /// Serve every public HTTP and gRPC request over native TLS from
    /// `tls.dir`, as `WYRD_SERVER_TLS_DIR` does: the HTTP bind becomes the
    /// one listener, and [`WyrdTestServer::base_url`] and
    /// [`WyrdTestServer::grpc_url`] report `https` URLs for it. Startup
    /// waits until the listener presents a certificate that verifies
    /// against `tls.ca_path` for `tls.server_name`.
    #[must_use]
    pub fn with_server_tls_for_test(mut self, tls: &TestBifrostPeerTls) -> Self {
        self.server_tls = Some(tls.clone());
        self
    }

    /// Install a synchronous [`wyrd_server::PublicDispatch`] hook on this test
    /// server's native TLS listener before HTTP and gRPC dispatch.
    #[must_use]
    pub fn with_public_dispatch_for_test(mut self, dispatch: wyrd_server::PublicDispatch) -> Self {
        self.public_dispatch = Some(dispatch);
        self
    }

    /// Install a test-only [`crate::request_gate::RequestGate`] in front of
    /// the composed router so browser journeys can hold real authenticated
    /// requests and observe release, completion, or client cancellation.
    #[must_use]
    pub fn with_request_gate_for_test(
        mut self,
        gate: Arc<crate::request_gate::RequestGate>,
    ) -> Self {
        self.request_gate = Some(gate);
        self
    }

    /// Trust `header` as the client address of requests whose peer is inside
    /// `proxies` (IP addresses or CIDR blocks), as a deployment behind a
    /// trusted ingress does.
    #[must_use]
    pub fn with_trusted_ingress_for_test(mut self, proxies: &[&str], header: &str) -> Self {
        self.trusted_ingress = Some((
            proxies.iter().map(|proxy| (*proxy).to_owned()).collect(),
            header.to_owned(),
        ));
        self
    }

    /// Self-collect this server's safe platform diagnostics, as
    /// `WYRD_SELF_COLLECT_SERVER_TRACES=true` does.
    #[must_use]
    pub fn with_server_trace_self_collection_for_test(mut self) -> Self {
        self.self_collect_server_traces = true;
        self
    }

    /// Read platform fleet metrics from the Prometheus-compatible backend at
    /// `url`, presenting `bearer_token` when one is given, as
    /// `[platform_metrics]` and its token environment variables do.
    #[must_use]
    pub fn with_platform_metrics_for_test(
        mut self,
        url: &str,
        bearer_token: Option<secrecy::SecretString>,
    ) -> Self {
        self.platform_metrics = Some(Box::new(wyrd_server::config::PlatformMetricsConfig {
            url: Some(url.to_owned()),
            bearer_token,
        }));
        self
    }

    /// Register the test-support MCP context probe in this server's `/mcp`
    /// tool catalog.
    ///
    /// Default off. Only MCP connectivity journeys opt in: the probe is not a
    /// production capability and must not appear in the catalog an ordinary
    /// test server serves, so this is the single explicit switch that exposes
    /// it. Compiling `test-support` alone never registers it.
    #[must_use]
    pub fn with_mcp_context_probe_for_test(mut self) -> Self {
        self.mcp_context_probe = true;
        self
    }

    /// Boot with `config` as `[kms]` instead of the default generated file
    /// key, through the same facade construction production uses.
    ///
    /// A rotation journey points a second server at the first server's
    /// [`WyrdTestServer::kms_dir_for_test`] with a new active key and the old
    /// one retained.
    #[must_use]
    pub fn with_kms_for_test(mut self, config: KmsConfig) -> Self {
        self.kms = Some(config);
        self
    }

    /// Start the hosted Verifier blocks under `limits` instead of the
    /// defaults with no prewarmed worker, through the same Deployment limits
    /// configuration production reads.
    #[must_use]
    pub const fn with_verification_limits_for_test(mut self, limits: HostedLimits) -> Self {
        self.verification_limits = Some(limits);
        self
    }

    /// Run the queued runtime under `limits` instead of the production
    /// defaults, through the same configuration production reads its queued
    /// execution slots and deadline from.
    #[must_use]
    pub fn with_verification_runtime_limits_for_test(mut self, limits: RuntimeLimits) -> Self {
        self.verification_runtime_limits = Some(Box::new(limits));
        self
    }

    /// End each direct verification `timeout` after its arrival instead of
    /// the default, keeping every other hosted limit already selected.
    #[must_use]
    pub fn with_verify_timeout_for_test(mut self, timeout: Duration) -> Self {
        self.verification_limits = Some(HostedLimits {
            verify_timeout: timeout,
            ..self
                .verification_limits
                .unwrap_or_else(test_verification_limits)
        });
        self
    }

    /// Start the hosted Verifier blocks over `worker` instead of the shipped
    /// same-profile `wyrd-server`, through the same startup input production
    /// fills with its own executable.
    #[must_use]
    pub fn with_verification_worker_for_test(mut self, worker: std::path::PathBuf) -> Self {
        self.verification_worker = Some(worker);
        self
    }

    /// Force the bound readiness phase to fail and exercise startup rollback.
    #[must_use]
    pub fn with_readiness_failure_for_test(mut self) -> Self {
        self.readiness_failure = true;
        self
    }

    /// Panic the bound serve task once its production drain has returned.
    ///
    /// The panic is deferred until after `BoundServer::run` completes so bound
    /// startup still reaches readiness; a task that panicked earlier would fail
    /// startup rollback instead of teardown. Aborting the task would instead
    /// surface [`tokio::task::JoinError::is_cancelled`], which is not the signal
    /// a teardown seam is required to refuse.
    #[must_use]
    pub fn with_serve_task_panic_for_test(mut self) -> Self {
        self.serve_task_panic_for_test = true;
        self
    }

    /// Make the bound serve task refuse to complete until teardown aborts it.
    ///
    /// The task serves and runs the production drain normally, then never
    /// returns, so teardown's graceful budget always expires. The supplied
    /// flag is set when the stalled task is dropped, allowing a test to prove
    /// that a timed-out drain was followed by an abort and join.
    #[must_use]
    pub fn with_stalled_drain_for_test(mut self, aborted: Arc<AtomicBool>) -> Self {
        self.stalled_drain_for_test = Some(aborted);
        self
    }

    /// Compose the production verification runtime when this server binds.
    ///
    /// Only a bound server runs it: a server from [`Self::start_in_process`]
    /// that is never bound serves no background capability.
    ///
    /// Default off: the scheduler and runner otherwise claim queue work in the
    /// background and race journeys that drive the queue directly. Only a
    /// journey proving the production composition opts in.
    #[must_use]
    pub const fn with_verification_runtime_for_test(mut self) -> Self {
        self.verification_runtime = true;
        self
    }

    /// Bound the production shutdown drain this server binds with.
    ///
    /// Copied into `WyrdServerConfig.shutdown.drain_ms` in
    /// [`bind`](WyrdTestServer::bind) and nowhere else, so it narrows the real
    /// production drain budget instead of replacing production's shutdown
    /// implementation. `Duration::ZERO` is how a journey reaches the
    /// already-expired branch deterministically.
    #[must_use]
    pub const fn with_shutdown_drain_for_test(mut self, drain: Duration) -> Self {
        self.shutdown_drain_for_test = Some(drain);
        self
    }

    /// Route every runtime Postgres pool this server opens through `proxy`,
    /// so a journey can silently stall the server's notification listeners
    /// while its request connections keep flowing.
    ///
    /// Only the runtime pools move; fixture setup and the test's own
    /// superuser reads still dial the database directly.
    #[must_use]
    pub fn with_postgres_proxy_for_test(
        mut self,
        proxy: Arc<crate::listener_stall::ListenerStallProxy>,
    ) -> Self {
        self.postgres_proxy_for_test = Some(proxy);
        self
    }

    /// Resolve this server's one Bifrost storage owner from explicit I/O bounds.
    ///
    /// The value is both the input to the owner's policy resolution and the
    /// value composed into `BifrostRuntimeConfig.storage`, so the harness never
    /// carries two answers about what the node's storage owner is allowed to
    /// spend. Used by cluster journeys to make a declared metadata-cache mode a
    /// real boot input.
    #[must_use]
    pub const fn with_bifrost_storage_io_for_test(
        mut self,
        storage_io: wyrd_server_bifrost::config::BifrostStorageIoConfig,
    ) -> Self {
        self.bifrost_storage_io = storage_io;
        self
    }

    /// Bind a test server to caller-reserved HTTP and gRPC addresses.
    #[must_use]
    pub fn with_bind_addrs_for_test(
        mut self,
        http: std::net::SocketAddr,
        grpc: std::net::SocketAddr,
    ) -> Self {
        self.bind_addrs = Some((http, grpc));
        self
    }
    /// Override the storage backend used by the test server.
    ///
    /// By default the server uses a local filesystem backend backed by a
    /// `tempdir`. Call this to start the server against a real cloud backend
    /// (e.g. S3/RustFS) for multipart or end-to-end storage tests. Credentials
    /// must be present in the calling process's environment. A Local backend
    /// declares its native `start_after` listing like the default, so a bound
    /// server's Forge worker starts; supply a plain handle through
    /// [`Self::with_storage_handle`] to exercise the incapable backend.
    #[must_use]
    pub fn with_storage_settings(mut self, settings: StorageSettings) -> Self {
        self.storage_settings = Some(settings);
        self
    }

    /// Inject a pre-built storage handle.
    ///
    /// Use this when a test needs a handle assembled outside the settings path,
    /// such as one sharing an operator with another harness. The in-process
    /// server skips the boot health probe. Takes precedence over
    /// [`Self::with_storage_settings`].
    #[must_use]
    pub fn with_storage_handle(mut self, handle: Arc<StorageHandle>) -> Self {
        self.storage_handle = Some(handle);
        self
    }

    /// Override the access token TTL for all exchange paths.
    ///
    /// Use this in TTL-expiry journey tests to mint short-lived tokens without
    /// waiting for the five-minute production default. Pair with
    /// [`Self::with_auth_verify_settings`] to reduce the clock-skew tolerance.
    #[must_use]
    pub fn with_access_ttl(mut self, ttl: ChronoDuration) -> Self {
        self.access_ttl = Some(ttl);
        self
    }

    /// Replace the token verifier settings.
    ///
    /// Use this to reduce `allowed_clock_skew` to near-zero for TTL journey
    /// tests so a real `exp` can be observed without a multi-minute sleep.
    #[must_use]
    pub fn with_auth_verify_settings(mut self, settings: WyrdAuthVerifySettings) -> Self {
        self.auth_verify_settings = Some(settings);
        self
    }

    /// Boot trusted OIDC issuers from `[[trusted_issuers]]` config DTOs.
    ///
    /// At [`Self::start_in_process`] these are discovered and seeded into
    /// Postgres via the production [`seed_trusted_issuers`] path, and the
    /// verifier's external (foreign-OIDC) path is wired to the Postgres-backed
    /// [`PgIssuerResolver`] exactly the way a self-hosted deployment boots.
    /// Every entry binds to the fixture's implicit `DataTenantId`. Boot fails
    /// closed if discovery is unreachable.
    #[must_use]
    pub fn with_trusted_issuer_configs(mut self, configs: Vec<IssuerEntry>) -> Self {
        self.trusted_issuer_configs = configs;
        self
    }

    /// Boot workload bindings from `[[workload_bindings]]` config DTOs.
    ///
    /// At [`Self::start_in_process`] these run through the production
    /// [`build_workload_bindings`] boot path and are seeded into Postgres via
    /// [`seed_workload_bindings`], each bound to the fixture's implicit
    /// `DataTenantId`.
    #[must_use]
    pub fn with_workload_binding_configs(mut self, configs: Vec<WorkloadBindingEntry>) -> Self {
        self.workload_binding_configs = configs;
        self
    }

    /// Register `Mcp` Card files at startup through `[[mcp.registrations]]`.
    ///
    /// Start declares each file through the production boot path, bound to
    /// the fixture's implicit tenant, exactly the way a deployment registers
    /// the external MCP servers its `server.toml` lists.
    #[must_use]
    pub fn with_mcp_registrations(mut self, cards: Vec<std::path::PathBuf>) -> Self {
        self.mcp_registration_cards = cards;
        self
    }

    /// Use a shorter Forge interval for scheduler-driven integration journeys.
    #[must_use]
    pub fn with_forge_interval(mut self, interval: Duration) -> Self {
        self.forge_interval = interval;
        self
    }

    /// Inject a deterministic WAL sync delay for failure tests.
    /// Production server construction never uses this test-builder option.
    #[must_use]
    pub fn with_wal_sync_delay(mut self, delay: Duration) -> Self {
        self.wal_sync_delay = delay;
        self
    }

    /// Override Scribe admission limits for deterministic test-tier probes.
    #[must_use]
    pub fn with_scribe_admission_for_test(mut self, admission: AdmissionConfig) -> Self {
        self.scribe_admission = Some(admission);
        self
    }

    /// Replaces the shared Gate-and-Scribe ingest limits for deterministic journeys.
    ///
    /// The builder retains one copied immutable snapshot and supplies it to both
    /// owners during startup, preserving the production single-authority contract
    /// while allowing cap and cap-plus-one requests to remain small in tests.
    #[must_use]
    pub fn with_scribe_ingest_limits_for_test(mut self, limits: IngestLimits) -> Self {
        self.scribe_ingest_limits = limits;
        self
    }

    /// Sets `scribe.persistence_cpu_threads`, which also sizes the staging
    /// workers and the publication claim budget, so a journey can pin that
    /// budget instead of inheriting the host's parallelism.
    #[must_use]
    pub const fn with_scribe_persistence_cpu_threads_for_test(mut self, threads: usize) -> Self {
        self.scribe_workers.persistence_cpu_threads = Some(threads);
        self
    }

    /// Sets the explicit `scribe.coordination_threads`,
    /// `scribe.ingress_cpu_threads`, and `scribe.persistence_cpu_threads`;
    /// `None` leaves a count to the resource plan.
    #[must_use]
    pub(crate) const fn with_scribe_workers_for_test(
        mut self,
        workers: ScribeWorkerOverrides,
    ) -> Self {
        self.scribe_workers = workers;
        self
    }

    /// Sets `bifrost.resources.effective_cpu`, the operator cap that may only
    /// lower the injected or detected CPU.
    #[must_use]
    pub(crate) const fn with_effective_cpu_cap_for_test(mut self, cpu: usize) -> Self {
        self.effective_cpu_cap = Some(cpu);
        self
    }

    /// Select a scaled Scribe geometry for a real-server journey.
    ///
    /// This installs no second lifecycle policy: the value is the same
    /// validated geometry production boot derives from `ScribeRuntimeConfig`,
    /// so a journey can move the rotation limits and the assembled-object
    /// target down to test scale and still exercise the production controls.
    #[must_use]
    pub fn with_scribe_geometry_for_test(
        mut self,
        geometry: bifrost_oracle::scribe::geometry::ScribeGeometry,
    ) -> Self {
        self.scribe_geometry_for_test = Some(geometry);
        self
    }

    /// Installs deterministic controls in the real Scribe persistence graph.
    ///
    /// The controls are consumed only by the `test-support` build and preserve
    /// the production persistence, SQL publication, and retirement sequence.
    #[must_use]
    pub fn with_scribe_persistence_faults_for_test(
        mut self,
        faults: bifrost_oracle::scribe::persistence::PersistenceFaults,
    ) -> Self {
        self.scribe_persistence_faults_for_test = Some(faults);
        self
    }

    /// Run this server under one production Bifrost process target.
    ///
    /// The role set is derived by [`BifrostRoles::for_target`](wyrd_server_bifrost::config::BifrostRoles::for_target) — the same
    /// derivation `WYRD_TARGET` drives in production — so a Scribe-only test
    /// server activates exactly the subsystems a Scribe pod activates, without
    /// a test-specific topology.
    #[must_use]
    pub fn with_bifrost_target_for_test(mut self, target: ServerTarget) -> Self {
        self.bifrost_roles = wyrd_server_bifrost::config::BifrostRoles::for_target(target)
            .iter()
            .copied()
            .collect();
        self.forge_process_role = target;
        self
    }

    /// Retain one stable physical identity and role set across cluster restarts.
    #[must_use]
    pub(crate) fn with_bifrost_node(
        mut self,
        node_id: NodeId,
        roles: BTreeSet<BifrostRuntimeRole>,
    ) -> Self {
        self.node_id = Some(node_id);
        self.bifrost_roles = roles;
        self
    }

    /// Mount a caller-owned durable Bifrost data root that outlives the server.
    ///
    /// A pod restarted on its own volume is a new server composed over the
    /// same directory, which is what makes a Scribe's volume-coupled identity
    /// observable across restart.
    #[must_use]
    pub fn with_durable_bifrost_data_root(mut self, data_root: std::path::PathBuf) -> Self {
        self.bifrost_data_path = Some(data_root);
        self
    }

    /// Reuse a cluster-owned local Bifrost data directory for this node.
    #[must_use]
    pub(crate) fn with_bifrost_data_dir(mut self, data_dir: Option<Arc<TempDir>>) -> Self {
        self.bifrost_data_dir = data_dir;
        self
    }

    /// Injects complete process-visible resources into the production bootstrap.
    ///
    /// Tests vary raw observations through this seam; all server-minimum,
    /// shared-cap, lease, and partition calculations remain production-owned.
    #[must_use]
    pub(crate) fn with_system_resources_for_test(
        mut self,
        snapshot: SystemResourceSnapshot,
    ) -> Self {
        self.system_resources = Some(snapshot);
        self
    }

    /// Configure this node's Oracle query slot units explicitly.
    ///
    /// This is the same deployment knob production reads from
    /// `WYRD_BIFROST_ORACLE_QUERY_SLOT_LIMIT`: it replaces the memory-derived
    /// slot count, and server boot then splits it into the interactive and
    /// analytical class allocations. A journey proving that a class saturates
    /// sets it so the capacity under test is a stated number.
    #[must_use]
    pub fn with_oracle_query_slot_limit_for_test(mut self, slots: usize) -> Self {
        self.oracle_query_slot_limit = Some(slots);
        self
    }

    /// Configure the scanned bytes that earn one Oracle execution partition.
    ///
    /// This is the same deployment knob production reads from
    /// `WYRD_BIFROST_ORACLE_PARTITION_SCAN_BYTES`. A journey whose kilobyte
    /// tables must still plan distributed sets it to one byte, so every scan
    /// earns its full CPU-capped partition count.
    #[must_use]
    pub fn with_oracle_partition_scan_bytes_for_test(mut self, bytes: u64) -> Self {
        self.oracle_partition_scan_bytes = Some(bytes);
        self
    }

    /// Configure this node's Oracle runtime bounds explicitly.
    ///
    /// These are the same values production reads from `bifrost.oracle`, such
    /// as `WYRD_BIFROST_ORACLE_MAX_QUEUE_WAIT_MS`, and server boot applies them
    /// through the ordinary Oracle configuration path.
    #[must_use]
    pub fn with_oracle_runtime_for_test(
        mut self,
        config: wyrd_server_bifrost::config::OracleRuntimeConfig,
    ) -> Self {
        self.oracle_runtime = Some(config);
        self
    }

    /// Leave the process-global `tracing` subscriber unowned, so a journey
    /// can install the application's own telemetry pipeline, such as
    /// `wyrd_ai::otel::start_telemetry`, after the server starts.
    ///
    /// The server keeps a telemetry guard that installs nothing, so a failing
    /// test prints no captured spans or metrics.
    #[must_use]
    pub fn without_process_telemetry_for_test(self) -> Self {
        self.with_telemetry(Arc::new(wyrd_telemetry::init_test_only_no_global(
            wyrd_telemetry::TelemetryConfig::default(),
        )))
    }

    /// Attach the process-installed production telemetry pipeline.
    #[must_use]
    pub(crate) fn with_telemetry(mut self, telemetry: Arc<TelemetryGuard>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    /// Bind to cluster-reserved addresses and advertise the real private gRPC endpoint.
    #[must_use]
    pub(crate) fn with_bind_addrs(
        mut self,
        http: std::net::SocketAddr,
        grpc: std::net::SocketAddr,
    ) -> Self {
        self.bind_addrs = Some((http, grpc));
        self
    }

    /// Share one cluster-owned peer identity instead of provisioning a new one.
    ///
    /// Every replica in a topology must chain to the same peer CA, so a
    /// multi-node harness mints the authority once and hands each server the
    /// resulting material through this seat.
    #[must_use]
    pub fn with_peer_tls(mut self, tls: TestBifrostPeerTls) -> Self {
        self.peer_tls = Some(tls);
        self
    }

    /// Pin the exact private peer address this server binds and advertises.
    ///
    /// A cluster pins it per node so a restarted node comes back at the
    /// address membership already published for it, as a pod restarted on its
    /// own network identity does.
    #[must_use]
    pub fn with_peer_bind(mut self, bind: std::net::SocketAddr) -> Self {
        self.peer_bind = Some(bind);
        self
    }

    /// Build and start an in-process server.
    ///
    /// Without an attached guard, the server shares the process production
    /// telemetry, so `WYRD_LOG`/`RUST_LOG` trace every test server and a
    /// panic prints the captured spans and metrics. A process whose subscriber
    /// or metrics recorder already has another owner keeps that owner's.
    ///
    /// The server is composed on the shared Wyrd runtime, so every background
    /// owner it starts lives on the runtime [`WyrdTestServer`]'s `Drop` drives.
    /// It runs the current-authority propagation worker, so committed access
    /// changes reach its cache as they reach a production server's.
    /// Composed on a caller's current-thread runtime, those owners would wait
    /// on a thread the dropping test blocks, and teardown would never settle.
    ///
    /// # Errors
    /// Returns an error when database, storage, auth, or router state cannot be
    /// created, or when the composing task panics.
    pub async fn start_in_process(self) -> Result<WyrdTestServer, WyrdTestServerError> {
        let server = on_shared_runtime(move || self.compose_in_process()).await?;
        server.propagate_authority();
        Ok(server)
    }

    /// Composes the in-process server on the calling runtime.
    ///
    /// Only [`Self::start_in_process`] calls this, from the shared Wyrd runtime.
    ///
    /// # Errors
    /// Returns an error when database, storage, auth, or router state cannot be created.
    async fn compose_in_process(mut self) -> Result<WyrdTestServer, WyrdTestServerError> {
        if self.telemetry.is_none() {
            self.telemetry = crate::bifrost::shared_process_telemetry_for_test()
                .ok()
                .map(|(guard, _capture)| guard);
        }
        let fixture = PgFixture::start().await;
        let fixture =
            Arc::new(fixture.map_err(|error| WyrdTestServerError::Start(error.to_string()))?);
        let tenant_id = fixture.data_tenant_id();
        let mut conn = fixture.tenant_conn().await.map_err(sql)?;
        seed_builtin_roles_for_tenant(&mut conn, tenant_id)
            .await
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        provision_system_principal(&mut conn, Attribution::unresolved())
            .await
            .map_err(sql)?;
        conn.commit().await.map_err(sql)?;

        let (storage_root, storage) = if let Some(handle) = self.storage_handle.take() {
            (None, handle)
        } else {
            let (root, settings) = if let Some(settings) = self.storage_settings.take() {
                (None, settings)
            } else {
                let root = tempfile::tempdir()
                    .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
                let settings = StorageSettings {
                    backend: BackendConfig::Local {
                        root: root.path().to_path_buf(),
                    },
                    require_encryption: false,
                    presign_ttl: Duration::from_mins(10),
                    part_size_bytes: 16 * 1024 * 1024,
                    multipart_threshold_bytes: 100 * 1024 * 1024,
                };
                (Some(Arc::new(root)), settings)
            };
            let handle = StorageHandle::from_settings(settings)
                .await
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
            (root, handle)
        };
        Box::pin(self.start_with_resources(fixture, storage, storage_root)).await
    }

    /// Start a server over shared cluster resources.
    ///
    /// The caller owns the shared fixture, storage root, and catalog for the
    /// lifetime of every server created from them. Each server still binds
    /// its own HTTP and gRPC sockets and creates its own application state.
    ///
    /// # Errors
    ///
    /// Returns an error when another Rustls provider already owns the process,
    /// or fixture resources, authentication state, Forge, Scribe, or the
    /// application router cannot be constructed. Cancellation may leave
    /// fixture-owned database setup committed, but no server task is retained.
    ///
    /// # Panics
    ///
    /// Panics if the static test signing key id is rejected as invalid.
    pub(crate) async fn start_with_resources(
        mut self,
        fixture: Arc<PgFixture>,
        storage: Arc<StorageHandle>,
        storage_root: Option<Arc<TempDir>>,
    ) -> Result<WyrdTestServer, WyrdTestServerError> {
        wyrd_tls::install_crypto_provider()
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        // Keep one governor and one DataFusion pool in this graph. Forge and
        // AppState must observe the same pool so query and rewrite admission
        // share accounting rather than silently creating independent budgets.
        let tenant_id = fixture.data_tenant_id();
        let (runtime_wyrd, runtime_vala) = match &self.postgres_proxy_for_test {
            Some(proxy) => {
                let dsns = fixture
                    .runtime_dsns()
                    .map_err(|error| WyrdTestServerError::Start(error.to_string()))
                    .and_then(|dsns| {
                        proxy
                            .route(&dsns)
                            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
                    })?;
                let wyrd = wyrd_sql::WyrdPostgres::connect_from_dsns(&dsns).await;
                let vala = vala_sql::ValaPostgres::connect_from_dsns(&dsns).await;
                wyrd.and_then(|wyrd| Ok((wyrd, vala?)))
            }
            None => fixture.fresh_runtime_handles().await,
        }
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;

        let start = |error: String| WyrdTestServerError::Start(error);
        let postgres = Arc::new(ServerPostgres::from_parts(runtime_wyrd, runtime_vala));
        let resource_roles = self
            .bifrost_roles
            .iter()
            .map(|role| match role {
                BifrostRuntimeRole::Scribe => BifrostRole::Scribe,
                BifrostRuntimeRole::ForgeCoordinator | BifrostRuntimeRole::ForgeWorker => {
                    BifrostRole::Forge
                }
                BifrostRuntimeRole::Oracle => BifrostRole::Oracle,
            })
            .collect();
        let data_dir = self.bifrost_data_dir.clone().unwrap_or(Arc::new(
            tempfile::tempdir().map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
        ));
        let bifrost_data_path = self
            .bifrost_data_path
            .clone()
            .unwrap_or_else(|| data_dir.path().to_path_buf());
        let data_root = BifrostDataRoot::prepare(&bifrost_data_path)
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        let scratch_root = data_root.oracle_spill().to_path_buf();
        let volume_roots = (!self.bifrost_roles.is_empty()).then(|| data_root.volume_roots());
        let snapshot = self.system_resources.unwrap_or(SystemResourceSnapshot {
            memory_limit_bytes: HARNESS_NODE_MEMORY_LIMIT_BYTES,
            effective_cpu: 4,
            scratch_capacity_bytes: 4 * 1024 * 1024 * 1024,
            scratch_available_bytes: 4 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        });
        // The same configuration boot reads, projected onto the resource
        // policy through the production translation.
        let mut bifrost_config = wyrd_server_bifrost::config::BifrostRuntimeConfig::default();
        bifrost_config.resources.effective_cpu = self.effective_cpu_cap;
        bifrost_config.resources.oracle_query_slot_limit = self.oracle_query_slot_limit;
        bifrost_config.resources.oracle_partition_scan_bytes = self.oracle_partition_scan_bytes;
        bifrost_config.scribe.coordination_threads = self.scribe_workers.coordination_threads;
        bifrost_config.scribe.ingress_cpu_threads = self.scribe_workers.ingress_cpu_threads;
        bifrost_config.scribe.persistence_cpu_threads = self.scribe_workers.persistence_cpu_threads;
        bifrost_config.scribe.ingest_request_bytes = self.scribe_ingest_limits.max_frame_bytes;
        self.scribe_outbox.apply(&mut bifrost_config.scribe);
        bifrost_config.storage = self.bifrost_storage_io;
        if let Some(oracle) = self.oracle_runtime.clone() {
            bifrost_config.oracle = oracle;
        }
        let runtime_resources =
            BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
                snapshot,
                bifrost_config.resource_policy(resource_roles, Some(scratch_root), volume_roots),
                self.scribe_ingest_limits.max_frame_bytes,
            )
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        let bifrost_resources = runtime_resources
            .compose_roles()
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        // Same boot order as production: resources, then the one storage owner,
        // then the catalog that runs its Iceberg I/O through it.
        let mut bifrost_storage = BifrostStorage::new(
            storage.backend_config(),
            bifrost_oracle::storage::BifrostStoragePolicy::resolve(
                self.bifrost_storage_io.to_storage_config(),
                u64::try_from(bifrost_resources.plan().managed_memory_bytes).unwrap_or(u64::MAX),
                bifrost_resources.oracle().is_some(),
            )
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
        )
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        let mut object_reads = None;
        bifrost_storage = bifrost_storage.with_objects_for_test(|objects| {
            let probe = ObjectReadProbe::new(objects);
            object_reads = Some(Arc::clone(&probe));
            probe
        });
        let object_reads = object_reads.expect("the probe wraps the store it was given");
        if let Some(oracle) = bifrost_resources.oracle() {
            bifrost_storage = bifrost_storage
                .with_oracle_caches(&oracle.metadata())
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        }
        let bifrost_storage = Arc::new(bifrost_storage);
        let bifrost = test_catalog(&fixture, Arc::clone(&bifrost_storage)).await?;
        let target = self.forge_process_role;
        // Mirrors production: a Scribe-bearing node reclaims the identity stored
        // beside its durable volume, so a restarted child is the same node
        // rather than a new one holding another node's WAL.
        let node_id = match self.node_id {
            Some(node_id) => node_id,
            None if self.bifrost_roles.contains(&BifrostRuntimeRole::Scribe) => {
                let stored = wyrd_server::boot::node_identity::ScribeNodeIdentityStore::new(
                    data_root.wal().to_path_buf(),
                )
                .load_or_create()
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
                NodeId::new(Uuid::from_bytes(*stored.as_bytes()))
            }
            None => NodeId::new(Uuid::now_v7()),
        };
        let cluster_registry = if let Some(timing) = self.role_timing {
            ClusterRegistry::new_with_role_timing(postgres.vala().clone(), node_id, timing)
        } else {
            ClusterRegistry::new(postgres.vala().clone(), node_id)
        };
        // Mirrors production boot: a server without peer mode serves no
        // private listener, so it offers only its own roles as candidates.
        let cluster_registry = Arc::new(if self.peer_tls.is_some() {
            cluster_registry
        } else {
            cluster_registry.process_local()
        });
        let forge_config = self.forge_config.unwrap_or_default();
        let (forge_clock, forge_clock_control) = ForgeClock::manual(Utc::now());
        let forge_scheduler_trigger = ForgeSchedulerTrigger::new();
        let forge_object_store = (self
            .bifrost_roles
            .contains(&BifrostRuntimeRole::ForgeCoordinator)
            || self
                .bifrost_roles
                .contains(&BifrostRuntimeRole::ForgeWorker))
        .then(|| ForgeObjectStoreControl::new(&bifrost_storage));
        let composed_forge_object_store = forge_object_store
            .as_ref()
            .map(|control| Arc::clone(control) as Arc<dyn bifrost_oracle::forge::ForgeObjectStore>);
        let test_controls = BifrostTestControls {
            forge_clock,
            forge_scheduler_trigger: forge_scheduler_trigger.clone(),
            forge_completion_observer: self.forge_completion_observer.clone(),
            forge_config: Some(forge_config),
            forge_catalog: self.forge_catalog,
            forge_object_store: composed_forge_object_store,
            scribe_wal_sync_delay: self.wal_sync_delay,
            scribe_geometry: self.scribe_geometry_for_test,
            scribe_persistence_faults: self
                .scribe_persistence_faults_for_test
                .clone()
                .unwrap_or_default(),
            scribe_admission: self.scribe_admission,
            role_timing: self.role_timing,
        };
        // Reserving the port here — before composition — is what lets the node
        // advertise the exact address its listener will hold. Binding and
        // dropping an ephemeral socket is the only way to learn a free port
        // ahead of the production bind, which happens later in `start`.
        if self.peer_tls.is_some() && self.peer_bind.is_none() {
            self.peer_bind = Some(reserve_loopback_addr()?);
        }
        let peer_tls = self
            .peer_tls
            .as_ref()
            .map(TestBifrostPeerTls::bifrost_peer_tls)
            .transpose()?;
        let mut config = WyrdServerConfig {
            role: target,
            bifrost: bifrost_config,
            ..WyrdServerConfig::default()
        };
        config.forge = ForgeRuntimeConfig {
            maintenance_interval_secs: Some(self.forge_interval.as_secs()),
            ..ForgeRuntimeConfig::default()
        };
        config.gateway = test_gateway_config(tenant_id, self.gateway_vault_backend.clone())?;
        if let Some(mock) = &self.github {
            let (http, _) = self.bind_addrs.ok_or_else(|| {
                WyrdTestServerError::Start("a GitHub App test server must start bound".to_owned())
            })?;
            let public_url = format!("http://{http}");
            mock.set_public_url(&public_url);
            // The mock redirects the browser back to this listener, so it is
            // also the deployment's origin unless a test chose another.
            config.http.public_url = Some(public_url.clone());
            config.github = wyrd_server::config::GithubConfig {
                public_url: Some(public_url),
                ..mock.server_config()
            };
        }
        if let Some(simulator) = &self.billing {
            config.billing = simulator.server_config();
        }
        config.deletion = self.deletion.clone();
        if let Some(public_url) = self
            .public_url
            .clone()
            .or_else(|| std::env::var("WYRD_PUBLIC_URL").ok())
        {
            config.http.public_url = Some(public_url);
        }
        config.http.tls_dir = self.server_tls.as_ref().map(|tls| tls.dir.clone());
        if let Some(endpoints) = self.gateway_endpoints {
            config.gateway.endpoints = endpoints;
        }
        if let Some(catalog) = self.gateway_price_catalog {
            config.gateway.price_catalog = *catalog;
        }
        if let Some(social) = &self.social {
            config.social = social.clone();
        }
        if let Some((proxies, header)) = &self.trusted_ingress {
            config.http.trusted_ingress.clone_from(proxies);
            config.http.client_address_header = Some(header.clone());
        }
        if let Some(limits) = self.limits {
            config.limits = wyrd_server::config::LimitsConfig {
                body_bytes: limits.body_bytes,
                audio_upload_bytes: limits.audio_upload_bytes,
                timeout_ms: u64::try_from(limits.timeout.as_millis()).unwrap_or(u64::MAX),
                concurrency: limits.concurrency,
            };
        }
        // Hosted blocks always start, so direct verification runs; only an
        // opted-in server runs the queued runtime over them.
        config.verification.enabled = true;
        config.verification.limits = self
            .verification_limits
            .unwrap_or_else(test_verification_limits);
        if let Some(limits) = self.verification_runtime_limits.take() {
            config.verification.runtime = *limits;
        }
        let (kms, kms_dir) = if let Some(kms) = self.kms.take() {
            (kms, self.kms_dir.take())
        } else {
            let (kms, dir) = generated_kms()?;
            (kms, Some(dir))
        };
        config.kms = kms;
        config.auth.tenant_slug = Some(
            fixture
                .tenant_slug()
                .parse()
                .map_err(|error: wyrd_spec::ids::IdError| start(error.to_string()))?,
        );
        config.mcp.registrations = self
            .mcp_registration_cards
            .iter()
            .map(|card| {
                Ok(wyrd_server::config::McpRegistration {
                    tenant_key: fixture
                        .tenant_slug()
                        .parse()
                        .map_err(|error: wyrd_spec::ids::IdError| start(error.to_string()))?,
                    card: card.clone(),
                })
            })
            .collect::<Result<_, WyrdTestServerError>>()?;
        config.trusted_issuers = self.trusted_issuer_configs.clone();
        config.workload_bindings = self.workload_binding_configs.clone();
        if let Some(drain) = self.shutdown_drain_for_test {
            config.shutdown.drain_ms = u64::try_from(drain.as_millis()).unwrap_or(u64::MAX);
        }
        config.metrics.enabled = false;
        config.telemetry.self_collect_server_traces = self.self_collect_server_traces;
        if let Some(platform_metrics) = self.platform_metrics.take() {
            config.platform_metrics = *platform_metrics;
        }
        config.serve.mode = ServeMode::Both;
        let BootedServer {
            state,
            coordination_runtime,
            compaction_runtime,
            data_root: bifrost_data_root,
            workers,
        } = Box::pin(AppState::start(
            &config,
            StartInputs {
                // The test process's allocator is not observed; the ledger
                // is its only pressure reading.
                parent_committed: || 0,
                dependencies: BifrostExternalDependencies {
                    postgres,
                    storage,
                    bifrost_storage,
                    catalog: Arc::clone(&bifrost),
                    resources: bifrost_resources,
                    cluster: cluster_registry,
                    node_id,
                    // Must agree with `WyrdTestServer::grpc_url`: the address
                    // published into cluster membership is dialed by peer
                    // transports, and a TLS transport refuses a peer
                    // advertising a plaintext scheme. Membership carries the
                    // private peer endpoint, never the public gRPC one. The
                    // port is reserved before this point so the advertised
                    // value is the address the listener holds. A server
                    // without peer mode publishes production's undialable
                    // process-local marker instead.
                    advertise_addr: self.peer_bind.map_or_else(
                        || format!("local://{}", node_id.as_uuid()),
                        |bind| format!("https://{bind}"),
                    ),
                    data_root,
                },
                signing_key: crate::keys::private_key_pem(),
                kms: wyrd_server::boot::build_kms(&config)
                    .map_err(|error| start(error.to_string()))?,
                verify_settings: self.auth_verify_settings.unwrap_or_default(),
                token_exchange: self.access_ttl.map_or_else(
                    TokenExchangeSettings::default,
                    |access_ttl| TokenExchangeSettings {
                        access_ttl,
                        ..TokenExchangeSettings::default()
                    },
                ),
                permission_check: Arc::new(RbacCheck),
                peer_tls,
                worker: self.verification_worker.take().unwrap_or_else(|| {
                    Path::new(env!("WYRD_TESTING_PROFILE_DIR"))
                        .join(format!("wyrd-server{}", std::env::consts::EXE_SUFFIX))
                }),
                bifrost_test_controls: Some(test_controls),
                test_hooks: TestHooks {
                    mcp_context_probe: self.mcp_context_probe,
                    omit_token_verifier: self.omit_token_verifier,
                    hold_verification_runner: !self.verification_runtime,
                    provider_endpoints: self.provider_endpoints.take(),
                },
            },
        ))
        .await
        .map_err(|error| start(error.to_string()))?;
        let issuing_key = state
            .auth
            .issuing_key
            .clone()
            .ok_or_else(|| start("startup composed no issuing key".to_owned()))?;
        let (forge_publisher, _forge_inbox) = staging_file_channel(16)
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        let mut router = build_router(state.clone());
        let request_gate = self.request_gate.clone();
        if let Some(gate) = self.request_gate {
            router = router.layer(axum::middleware::from_fn(move |request, next| {
                let gate = Arc::clone(&gate);
                gate.middleware(request, next)
            }));
        }

        Ok(WyrdTestServer {
            inner: WyrdTestServerInner {
                request_gate,
                fixture,
                kms: config.kms.clone(),
                kms_dir,
                storage_root,
                bifrost_data_dir: data_dir,
                bifrost_data_path,
                bifrost_data_root,
                state,
                router,
                issuing_key,
                api_key: SecretString::from(String::new()),
                forge_publisher,
                bifrost_catalog: Arc::clone(&bifrost),
                forge_clock: forge_clock_control,
                forge_scheduler_trigger,
                forge_object_store,
                object_reads,
                forge_process_role: self.forge_process_role,
                node_id,
                verification_runtime: self.verification_runtime,
                query_stream_stall: std::sync::Mutex::new(Vec::new()),
                _coordination_runtime: coordination_runtime,
                _compaction_runtime: compaction_runtime,
            },
            mode: Mode::InProcess,
            shutdown_token: None,
            serve_handle: None,
            requested_bind: self.bind_addrs,
            peer_tls: self.peer_tls,
            server_tls: self.server_tls,
            public_dispatch: self.public_dispatch,
            _peer_tls_root: self.peer_tls_root,
            peer_bind: self.peer_bind,
            readiness_failure: self.readiness_failure,
            stalled_drain_for_test: self.stalled_drain_for_test,
            serve_task_panic_for_test: self.serve_task_panic_for_test,
            config: Box::new(config),
            workers: std::sync::Mutex::new(workers),
            bifrost_settled: false,
        })
    }

    /// Build, start, and bind the server to OS-assigned TCP sockets (HTTP + gRPC).
    ///
    /// Boots the **exact production server** — `WyrdServer::new(...).bind(...)`
    /// then `BoundServer::run()` — so bound-mode tests exercise the real
    /// composition (protected edge stack, gRPC ingest mount, readiness-driven
    /// health, supervisor) rather than a hand-rolled facsimile. Only the state
    /// origin differs from production: it is built from the per-test
    /// [`PgFixture`] instead of loaded config.
    ///
    /// Improves on the "find a free port, drop it, rebind" pattern: `bind`
    /// binds the OS-assigned `:0` listeners once and reports the concrete
    /// addresses, so there is no bind-then-rebind race.
    ///
    /// # Errors
    /// Returns an error when another Rustls provider already owns the process,
    /// startup fails, or socket binding fails. Cancellation may leave fixture
    /// database setup committed, while bound sockets close when owned state is
    /// dropped.
    pub async fn start_bound(mut self) -> Result<WyrdTestServer, WyrdTestServerError> {
        if self.bind_addrs.is_none() {
            self.bind_addrs = Some((reserve_loopback_addr()?, reserve_loopback_addr()?));
        }
        on_shared_runtime(move || async move {
            let srv = Box::pin(self.compose_in_process()).await?;
            Box::pin(srv.bind()).await
        })
        .await
    }
}

/// A deployment with no server running over it: its database, object storage
/// and the builder that serves it again.
pub struct StoppedServer {
    /// Serves the deployment again, over the stopped server's data root.
    builder: WyrdTestServerBuilder,
    /// Its database.
    fixture: Arc<PgFixture>,
    /// Its object storage.
    storage: Arc<StorageHandle>,
    /// Lifetime guard of locally backed storage.
    storage_root: Option<Arc<TempDir>>,
}

impl StoppedServer {
    /// The deployment's database.
    #[must_use]
    pub fn pg_fixture(&self) -> &PgFixture {
        &self.fixture
    }

    /// The local directory of the deployment's object storage; `None` when
    /// the server was given storage settings or a handle.
    #[must_use]
    pub fn local_storage_root(&self) -> Option<&Path> {
        self.storage_root.as_deref().map(TempDir::path)
    }

    /// The server's volume: accepted rows not yet published, and scratch space.
    ///
    /// # Panics
    /// Panics when the server that stopped had none, which no start allows.
    #[must_use]
    pub fn volume(&self) -> &Path {
        self.builder
            .bifrost_data_path
            .as_deref()
            .expect("a stopped server keeps its volume")
    }

    /// Replaces the deployment's database with `fixture` and its server volume
    /// with `volume`, both copied at one recovery point. The caller keeps
    /// `volume` until the server stops.
    #[must_use]
    pub fn restored_from(mut self, fixture: PgFixture, volume: std::path::PathBuf) -> Self {
        self.fixture = Arc::new(fixture);
        self.builder.bifrost_data_path = Some(volume);
        self
    }

    /// Serves the deployment again on new loopback sockets.
    ///
    /// # Errors
    /// Returns an error when the server fails to start or bind.
    pub async fn start_bound(self) -> Result<WyrdTestServer, WyrdTestServerError> {
        let Self {
            mut builder,
            fixture,
            storage,
            storage_root,
        } = self;
        if builder.bind_addrs.is_none() {
            builder.bind_addrs = Some((reserve_loopback_addr()?, reserve_loopback_addr()?));
        }
        on_shared_runtime(move || async move {
            let server =
                Box::pin(builder.start_with_resources(fixture, storage, storage_root)).await?;
            Box::pin(server.bind()).await
        })
        .await
    }
}

/// Starts a server on the shared Wyrd runtime and returns it to the caller.
///
/// Every start path composes and binds through here, so each listener,
/// serve task, and background owner the server starts lives on the runtime
/// [`WyrdTestServer`]'s `Drop` drives. Started on a caller's current-thread
/// runtime, those owners would wait on a thread the dropping test blocks, and
/// teardown would never settle. `start` builds the future on the blocking
/// thread because composition futures are not `Send`.
///
/// # Errors
/// Returns the start failure, or [`WyrdTestServerError::Join`] when the
/// starting thread panics.
pub(crate) async fn on_shared_runtime<F, Fut>(
    start: F,
) -> Result<WyrdTestServer, WyrdTestServerError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<WyrdTestServer, WyrdTestServerError>>,
{
    tokio::task::spawn_blocking(move || wyrd_runtime::runtime().block_on(start()))
        .await
        .map_err(|error| WyrdTestServerError::Join(format!("server start: {error}")))?
}

/// Bound a journey's Scribe flush settles within.
///
/// A flush that cannot settle is a wedged Scribe, not a slow one: without this
/// bound a journey polling for published rows blocks its caller forever and
/// reports nothing, so the harness names the failure instead.
const FLUSH_BIFROST_BOUND: std::time::Duration = std::time::Duration::from_mins(1);

/// Pause between baseline status reads in [`WyrdTestServer::wait_for_baseline`].
const BASELINE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Pause between queue reads in [`WyrdTestServer::wait_for_hosted_waiters`].
const HOSTED_WAITERS_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Operator binding every test server declares for `Environment` gateway credentials.
pub const TEST_GATEWAY_CREDENTIAL_BINDING: &str = "test-provider-key";

/// Operator binding every test server declares for Anthropic `Environment`
/// gateway credentials.
pub const TEST_GATEWAY_ANTHROPIC_BINDING: &str = "test-anthropic-key";

/// Operator binding every test server declares for Gemini `Environment`
/// gateway credentials.
pub const TEST_GATEWAY_GEMINI_BINDING: &str = "test-gemini-key";

/// Operator binding every test server declares for Vertex `Environment`
/// gateway credentials, used as a static bearer access token.
pub const TEST_GATEWAY_VERTEX_BINDING: &str = "test-vertex-key";

/// Operator binding every test server declares for Jev `Environment`
/// gateway credentials, presented as a bearer API key.
pub const TEST_GATEWAY_JEV_BINDING: &str = "test-jev-key";

/// Environment variable every test server's operator bindings read, per
/// resolution, as the provider key.
pub const TEST_GATEWAY_PROVIDER_KEY_VARIABLE: &str = "WYRD_TEST_GATEWAY_PROVIDER_KEY";

/// External secret backend every test server declares for gateway credentials.
pub const TEST_GATEWAY_SECRET_BACKEND: &str = "test-vault";

/// Environment variable the declared test Vault backend reads its token from.
pub const TEST_GATEWAY_VAULT_TOKEN_VARIABLE: &str = "WYRD_TEST_GATEWAY_VAULT_TOKEN";

/// Builds the fixed operator gateway configuration test servers expose.
///
/// Tenant journeys can then create `Environment` credentials over the
/// bindings and `ExternalSecret` credentials under the backend's `openai`
/// prefix by name without a per-test harness option. Each binding is assigned
/// to `tenant` for one built-in provider — `openai`, `anthropic`, `gemini`, or
/// `vertex` — and the backend prefix to `openai`. Every binding reads
/// [`TEST_GATEWAY_PROVIDER_KEY_VARIABLE`] and the backend token another
/// variable; neither must exist for administration, which does not resolve
/// plaintext, and a dispatching journey sets the provider key before calling.
///
/// # Errors
///
/// Returns [`WyrdTestServerError::Start`] if a fixture name violates the
/// canonical Wyrd name grammar.
fn test_gateway_config(
    tenant: DataTenantId,
    vault_backend: Option<(Url, String)>,
) -> Result<GatewayConfig, WyrdTestServerError> {
    let invalid = |error: wyrd_spec::ids::IdError| WyrdTestServerError::Start(error.to_string());
    let assignment = |provider: &str| {
        Ok(wyrd_gateway::CredentialAssignment {
            tenant,
            provider: wyrd_spec::ids::ProviderId::new(provider).map_err(invalid)?,
            host: None,
        })
    };
    let binding = |name: &str, provider: &str| {
        Ok((
            wyrd_spec::ids::CredentialBindingName::new(name).map_err(invalid)?,
            wyrd_server_gateway::GatewayCredentialBinding {
                secret: wyrd_spec::security::SecretRef::Env {
                    name: TEST_GATEWAY_PROVIDER_KEY_VARIABLE.to_owned(),
                },
                assignment: assignment(provider)?,
            },
        ))
    };
    Ok(wyrd_server_gateway::GatewayConfig {
        endpoints: wyrd_gateway::BuiltinEndpoints::default(),
        price_catalog: wyrd_server_gateway::GatewayPriceCatalogConfig::offline_for_test(),
        credential_bindings: [
            binding(TEST_GATEWAY_CREDENTIAL_BINDING, "openai")?,
            binding(TEST_GATEWAY_ANTHROPIC_BINDING, "anthropic")?,
            binding(TEST_GATEWAY_GEMINI_BINDING, "gemini")?,
            binding(TEST_GATEWAY_VERTEX_BINDING, "vertex")?,
            binding(TEST_GATEWAY_JEV_BINDING, "jev")?,
        ]
        .into_iter()
        .collect(),
        secret_backends: std::collections::BTreeMap::from([(
            wyrd_spec::ids::SecretBackendName::new(TEST_GATEWAY_SECRET_BACKEND).map_err(invalid)?,
            wyrd_server_gateway::VaultBackendConfig {
                address: match &vault_backend {
                    Some((address, _)) => address.clone(),
                    None => url::Url::parse("http://127.0.0.1:1")
                        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
                },
                mount: "secret".to_owned(),
                token: wyrd_spec::security::SecretRef::Env {
                    name: match &vault_backend {
                        Some((_, variable)) => variable.clone(),
                        None => TEST_GATEWAY_VAULT_TOKEN_VARIABLE.to_owned(),
                    },
                },
                namespace: None,
                ca_cert: None,
                paths: std::collections::BTreeMap::from([(
                    "openai".to_owned(),
                    assignment("openai")?,
                )]),
            },
        )]),
    })
}

/// Candidate ports tried before a reservation gives up on its band.
///
/// Bounded so a host whose band is genuinely saturated fails with a bind error
/// rather than walking tens of thousands of ports.
const RESERVATION_ATTEMPTS: u32 = 512;

/// The loopback port band reservations are drawn from, below the kernel's own.
///
/// A `:0` bind reports a port from the OS ephemeral range and releases it the
/// moment the probe listener drops, so the kernel may hand that exact port to
/// anyone before the server that asked for it binds. With several journey
/// processes reserving several ports each, that race is routine: a test fails
/// with `Address already in use` on a port nothing in the test ever used.
/// Drawing from below the kernel's range takes the kernel out of the contest —
/// it never auto-assigns there — leaving only sibling test processes, which
/// start at different offsets in the band and are fenced by [`claim_port`].
///
/// The band is fixed below the default ephemeral ranges of every supported
/// OS: Linux starts at 32768 and macOS at 49152.
// ponytail: assumes the OS default ephemeral range; a host that lowers it
// below 32768 reopens the race.
const RESERVATION_BAND: Range<u16> = 16384..32768;

/// Returns the built `wyrd-server` executable from the current Cargo profile
/// directory (produced by `mise run build:server`), failing closed if missing.
///
/// # Panics
/// Panics when `wyrd-server` has not been built in the active Cargo profile
/// directory.
#[must_use]
pub fn built_wyrd_server_bin() -> std::path::PathBuf {
    let path = std::path::Path::new(env!("WYRD_TESTING_PROFILE_DIR"))
        .join(format!("wyrd-server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "wyrd-server binary missing at {}; run `mise run build:server` before running server journeys",
        path.display()
    );
    path
}

/// Ask the OS for one currently free loopback address used by a bound harness
/// or by a test that hands the address to a server process it spawns.
///
/// Reserving before server composition gives membership a concrete nonzero
/// private endpoint. The production binder later claims this exact address, so
/// the port has to stay free across the gap — see [`RESERVATION_BAND`] for why
/// a `:0` bind does not keep it free and what is drawn from instead. The first
/// candidate is seeded from the process id so two test processes walking the
/// band concurrently do not walk it in step, and each candidate is first
/// claimed through [`claim_port`] so a sibling cannot take it in the gap; the
/// probe listener is dropped before the address is returned, exactly as the
/// production binder expects.
///
/// # Errors
///
/// Returns a bind error when no candidate in the band is free within
/// [`RESERVATION_ATTEMPTS`], when the port claim directory is unusable, or
/// when loopback binding or address lookup fails.
pub fn reserve_loopback_addr() -> Result<SocketAddr, WyrdTestServerError> {
    /// Process-wide offset into the band so successive reservations probe fresh ports.
    static CURSOR: AtomicU32 = AtomicU32::new(0);
    let band = RESERVATION_BAND;
    let span = u32::from(band.end - band.start);
    let seed = std::process::id().wrapping_mul(2_654_435_761);
    let mut last = None;
    for _ in 0..RESERVATION_ATTEMPTS.min(span) {
        let step = CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let offset = u16::try_from(seed.wrapping_add(step) % span)
            .map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
        let port = band.start + offset;
        if !claim_port(port)? {
            continue;
        }
        match bound_loopback_addr(port) {
            Ok(addr) => return Ok(addr),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        WyrdTestServerError::Bind("no loopback reservation band is available".to_owned())
    }))
}

/// Claims one band port for this process's lifetime across every test process.
///
/// A reserved port is released between the probe and the production bind, so
/// a sibling test process walking the band could reserve the same free port
/// in that gap and one server would fail with `Address already in use`. Each
/// candidate is therefore fenced by an exclusive advisory lock on a per-port
/// file under the shared temporary directory. The locked handle is leaked on
/// success, so the lock lasts until the process exits and the kernel drops it;
/// a crashed process therefore never strands a port.
///
/// Returns `false` when another process, or an earlier claim in this one,
/// already holds the port.
///
/// # Errors
///
/// Returns a bind error when the claim directory or lock file cannot be
/// created, or when locking fails for a reason other than contention.
fn claim_port(port: u16) -> Result<bool, WyrdTestServerError> {
    let dir = std::env::temp_dir().join("wyrd-test-ports");
    std::fs::create_dir_all(&dir).map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(port.to_string()))
        .map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
    match file.try_lock() {
        Ok(()) => {
            std::mem::forget(file);
            Ok(true)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(WyrdTestServerError::Bind(error.to_string()))
        }
    }
}

/// Binds one loopback port, reports the concrete address, and releases it.
///
/// # Errors
///
/// Returns a bind error when the port is taken or address lookup fails.
fn bound_loopback_addr(port: u16) -> Result<SocketAddr, WyrdTestServerError> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
    listener
        .local_addr()
        .map_err(|error| WyrdTestServerError::Bind(error.to_string()))
}

/// Poll a bound test server until it answers HTTP and its Oracle can route.
///
/// `/healthz` proves only that HTTP serves. A peer-mode Oracle activates later
/// in the peer serve task, and until that activation publishes membership a
/// query is refused as unroutable. So the poll also waits for
/// [`Oracle::is_ready`](wyrd_server_bifrost::Oracle::is_ready), the same check
/// `/readyz` reports, read in process rather than through the cached readiness
/// snapshot. A native TLS listener at `addr` is probed as
/// `tls.server_name`, trusting only `tls.ca_path`, so readiness also proves
/// the listener presents a verifiable certificate.
///
/// # Errors
///
/// Returns [`WyrdTestServerError::Start`] when another Rustls provider already
/// owns the process or the trust root cannot be read, or
/// [`WyrdTestServerError::Bind`] when the server does not become ready within
/// the bounded retry window. Cancellation stops polling without stopping the
/// independently owned server task.
async fn wait_for_ready(
    addr: SocketAddr,
    tls: Option<&TestBifrostPeerTls>,
    state: &AppState,
) -> Result<(), WyrdTestServerError> {
    wyrd_tls::install_crypto_provider()
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
    let start = |error: &dyn std::fmt::Display| WyrdTestServerError::Start(error.to_string());
    let (client, url) = match tls {
        None => (reqwest::Client::new(), format!("http://{addr}/healthz")),
        Some(tls) => {
            let ca = std::fs::read(&tls.ca_path).map_err(|error| start(&error))?;
            let client = reqwest::Client::builder()
                .tls_certs_only([reqwest::Certificate::from_pem(&ca).map_err(|e| start(&e))?])
                .resolve(&tls.server_name, addr)
                .build()
                .map_err(|error| start(&error))?;
            let url = format!("https://{}:{}/healthz", tls.server_name, addr.port());
            (client, url)
        }
    };
    for attempt in 0..30u32 {
        if client
            .get(&url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
            && state.bifrost_query().is_none_or(|oracle| oracle.is_ready())
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100 + (u64::from(attempt) * 10))).await;
    }
    Err(WyrdTestServerError::Bind(format!(
        "server at {url} never became ready"
    )))
}

#[derive(Clone, Copy)]
pub(crate) enum PrincipalTable {
    User,
    ServiceAccount,
}

/// Bind `role` to a fixture account at the scopes it was seeded with.
async fn grant_role(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
    table: PrincipalTable,
    role: &str,
) -> Result<(), WyrdTestServerError> {
    for (role, scope) in seeded_role_bindings(conn.data_tenant_id(), role) {
        bind_role(conn, principal_id, table, &role, &scope).await?;
    }
    Ok(())
}

/// The bindings each role [`WyrdTestServer::seed_role`] seeded in this
/// process grants: the stored role and scope of each part, keyed by tenant
/// and role name.
///
/// Process-wide so every node of a multi-node harness over one database binds
/// a seeded role alike. A role not seeded here, such as a builtin, binds
/// itself tenant-wide.
static SEEDED_ROLE_BINDINGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(DataTenantId, String), RoleBindings>>,
> = std::sync::LazyLock::new(Default::default);

/// The stored role and scope of each binding one seeded role grants.
type RoleBindings = Vec<(String, wyrd_spec::auth::PermissionScope)>;

/// Record that granting `role` in `tenant` binds `bindings`.
fn remember_role_bindings(tenant: DataTenantId, role: &str, bindings: RoleBindings) {
    SEEDED_ROLE_BINDINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((tenant, role.to_owned()), bindings);
}

/// What granting `role` in `tenant` binds: its seeded bindings, else the
/// role itself tenant-wide.
fn seeded_role_bindings(tenant: DataTenantId, role: &str) -> RoleBindings {
    SEEDED_ROLE_BINDINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(tenant, role.to_owned()))
        .cloned()
        .unwrap_or_else(|| vec![(role.to_owned(), wyrd_spec::auth::PermissionScope::All)])
}

/// Bind `role` to a fixture account at `scope` and advance the revision.
pub(crate) async fn bind_role(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
    table: PrincipalTable,
    role: &str,
    scope: &wyrd_spec::auth::PermissionScope,
) -> Result<(), WyrdTestServerError> {
    let role_id = lookup_role_id(conn, role).await?;
    insert_role_binding(
        conn,
        Uuid::now_v7(),
        role_id,
        subject_columns(principal_id, table),
        scope,
        RoleSource::Direct,
    )
    .await
    .map_err(sql)?;
    advance_authorization_revision(conn).await.map_err(sql)?;
    Ok(())
}

/// The binding columns of a fixture account.
fn subject_columns(principal_id: Uuid, table: PrincipalTable) -> SubjectColumns {
    match table {
        PrincipalTable::User => SubjectColumns {
            user_id: Some(principal_id),
            ..SubjectColumns::default()
        },
        PrincipalTable::ServiceAccount => SubjectColumns {
            service_account_id: Some(principal_id),
            ..SubjectColumns::default()
        },
    }
}

async fn lookup_role_id(
    conn: &mut TenantConn<'_>,
    role: &str,
) -> Result<Uuid, WyrdTestServerError> {
    role_by_name(conn, role)
        .await
        .map_err(sql)?
        .map(|row| row.id)
        .ok_or_else(|| WyrdTestServerError::Sql(format!("role not found: {role}")))
}

/// Deterministic per-tenant fixture-admin user id.
///
/// XORing a fixed base with the tenant key yields a stable, distinct id per
/// tenant, so each tenant's `auth_users` creator row is independent under RLS
/// and repeated `ensure_fixture_admin_for` calls stay idempotent.
fn fixture_admin_id(tenant_id: DataTenantId) -> Uuid {
    const BASE: u128 = 0x018f_0000_0000_7000_8000_0000_0000_0001;
    Uuid::from_u128(BASE ^ tenant_id.as_uuid().as_u128())
}

fn card_ref(kind: CardKind, name: &str) -> Result<CardRef, WyrdTestServerError> {
    Ok(CardRef {
        kind,
        name: CardName::new(name).map_err(|error| WyrdTestServerError::Auth(error.to_string()))?,
        version: VersionBlock::parse("1.0.0").expect("static semantic version block is valid"),
        uid: Some(
            CardUid::new(Uuid::now_v7().to_string()).expect("generated UUIDv7 is a valid CardUid"),
        ),
    })
}

/// The active Service account restricted to the `kind`/`name` family,
/// created with that restriction on first use.
///
/// Registration creates no principal, so this is how fixtures stand up the
/// family's unique scheduled runtime account.
///
/// # Errors
/// Returns an error when `kind` is not Service, or SQL fails.
pub(crate) async fn family_account(
    conn: &mut TenantConn<'_>,
    kind: &CardKind,
    name: &CardName,
    creator_id: Uuid,
) -> Result<Uuid, WyrdTestServerError> {
    let workload_kind = WorkloadKind::from_card_kind(kind).ok_or_else(|| {
        WyrdTestServerError::Unsupported(format!(
            "a family account requires a Service card, got {kind:?}"
        ))
    })?;
    let family = WorkloadFamily {
        kind: workload_kind,
        name: name.clone(),
    };
    if let Some(existing) = family_account_id(conn, &family).await.map_err(sql)? {
        return Ok(existing);
    }
    let id = Uuid::now_v7();
    insert_service_account(
        conn,
        id,
        "service",
        Some(&family),
        &format!("{name}-runtime"),
        None,
        Attribution::direct(PrincipalId::new(creator_id)),
    )
    .await
    .map_err(sql)?;
    Ok(id)
}

/// Seed the backing Card row for a fixture-created Service or Agent principal.
///
/// # Errors
/// Returns an error when the fixture spec cannot be encoded or Postgres rejects
/// the insert.
async fn seed_machine_card(
    conn: &mut TenantConn<'_>,
    machine_ref: &CardRef,
    creator_id: Uuid,
) -> Result<(), WyrdTestServerError> {
    let spec = match &machine_ref.kind {
        CardKind::Service => machine_card_spec(&machine_ref.kind)?,
        CardKind::Agent => {
            let prompt_ref = card_ref(CardKind::Prompt, &format!("{}-prompt", machine_ref.name))?;
            seed_prompt_card(conn, &prompt_ref, creator_id).await?;
            Spec::from_kind_and_value(
                &CardKind::Agent,
                serde_json::json!({
                    "prompt": prompt_ref,
                    "execution_route": { "kind": "native" },
                }),
            )
            .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?
        }
        other => {
            return Err(WyrdTestServerError::Auth(format!(
                "machine fixture card must be Service or Agent, got {other:?}"
            )));
        }
    };
    insert_fixture_card(conn, machine_ref, &spec, creator_id).await
}

/// Seed a minimal Prompt Card for fixture-created Agent principals.
///
/// # Errors
/// Returns an error when the prompt spec cannot be decoded or Postgres rejects
/// the insert.
async fn seed_prompt_card(
    conn: &mut TenantConn<'_>,
    card_ref: &CardRef,
    creator_id: Uuid,
) -> Result<(), WyrdTestServerError> {
    let spec = Spec::from_kind_and_value(
        &CardKind::Prompt,
        serde_json::json!({
            "provider": "openai",
            "model": "gpt-4o-mini",
            "messages": [{ "role": "user", "content": "Fixture agent." }]
        }),
    )
    .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
    insert_fixture_card(conn, card_ref, &spec, creator_id).await
}

/// Insert a fixture Card row inside the caller's tenant transaction.
///
/// # Errors
/// Returns an error when canonical hashing, JSON encoding, or the SQL insert
/// fails.
async fn insert_fixture_card(
    conn: &mut TenantConn<'_>,
    card_ref: &CardRef,
    spec: &Spec,
    creator_id: Uuid,
) -> Result<(), WyrdTestServerError> {
    let (spec_hash, _) = spec
        .canonical_hash_with_bytes()
        .map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
    let spec_json =
        serde_json::to_value(spec).map_err(|error| WyrdTestServerError::Auth(error.to_string()))?;
    let uid = card_ref
        .uid
        .as_ref()
        .ok_or_else(|| WyrdTestServerError::Auth("machine CardRef must carry a uid".to_owned()))?;

    sqlx::query(
        r"
        INSERT INTO wyrd.cards (
            card_uid,
            data_tenant_id,
            kind,
            name,
            version,
            spec,
            spec_hash,
            artifact_hash,
            labels,
            annotations,
            status,
            sub_principal_id, act_principal_id
        )
        VALUES (
            $1,
            wyrd.current_tenant(),
            $2,
            $3,
            $4,
            $5,
            $6,
            NULL,
            '{}'::jsonb,
            '{}'::jsonb,
            'active',
            $7, $7
        )
        ",
    )
    .bind(uid.as_uuid())
    .bind(card_ref.kind.wire_name())
    .bind(card_ref.name.as_str())
    .bind(card_ref.version.as_str())
    .bind(spec_json)
    .bind(spec_hash.as_str())
    .bind(creator_id)
    .execute(&mut **conn.transaction())
    .await
    .map_err(sql)?;

    Ok(())
}

/// Build the minimal fixture Card spec for a Service principal.
///
/// # Errors
/// Returns an error when the requested kind is not service-principal-backed.
fn machine_card_spec(kind: &CardKind) -> Result<Spec, WyrdTestServerError> {
    let value = match kind {
        CardKind::Service => serde_json::json!({}),
        other => {
            return Err(WyrdTestServerError::Auth(format!(
                "machine fixture card must be Service, got {other:?}"
            )));
        }
    };

    Spec::from_kind_and_value(kind, value)
        .map_err(|error| WyrdTestServerError::Auth(error.to_string()))
}

async fn parse_success<T>(response: Response<Body>) -> Result<T, WyrdTestServerError>
where
    T: serde::de::DeserializeOwned,
{
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| WyrdTestServerError::Io(error.to_string()))?;
    if !status.is_success() {
        let body = String::from_utf8_lossy(&body).into_owned();
        let code = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(|code| code.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_owned());
        return Err(WyrdTestServerError::Http { status, code, body });
    }
    serde_json::from_slice(&body).map_err(|error| WyrdTestServerError::Io(error.to_string()))
}

fn sql(error: impl std::fmt::Display) -> WyrdTestServerError {
    WyrdTestServerError::Sql(error.to_string())
}

/// Constructs the sole Redux catalog over the fixture's Vala tenant connection owner.
///
/// The returned catalog shares the fixture's migrated Postgres lifetime and the
/// caller-provided storage backend, matching the server's production ownership shape.
///
/// # Errors
///
/// Returns [`WyrdTestServerError::Start`] when the Redux catalog cannot connect
/// to its SQL catalog or construct its storage-backed Iceberg catalog.
pub(crate) async fn test_catalog(
    fixture: &PgFixture,
    storage: Arc<BifrostStorage>,
) -> Result<Arc<BifrostCatalog>, WyrdTestServerError> {
    let catalog = BifrostCatalog::new(
        fixture.catalog_dsn().expose_secret(),
        storage,
        fixture.vala_postgres().clone(),
    )
    .await
    .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
    Ok(Arc::new(catalog))
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505")
    )
}

/// Builds a control-plane storage owner over one already-built backend handle.
///
/// Used by cluster and Forge harnesses that need a catalog handle before any
/// node has composed its resources, and by the Forge capacity benchmark,
/// which commits table properties as an operator. It allocates no metadata
/// cache, because a control-plane catalog reads no hot Parquet footer; each
/// simulated node still constructs its own Oracle-funded owner when it starts.
///
/// # Panics
/// Panics when the default storage policy does not resolve or the backend's
/// object store cannot be built, which would mean the fixture is unusable.
#[must_use]
pub fn test_storage_owner(storage: &StorageHandle) -> Arc<BifrostStorage> {
    Arc::new(
        BifrostStorage::new(
            storage.backend_config(),
            bifrost_oracle::storage::BifrostStoragePolicy::resolve(
                bifrost_oracle::storage::BifrostStorageConfig::default(),
                u64::from(u32::MAX),
                false,
            )
            .expect("the default storage policy is valid"),
        )
        .expect("the fixture object store builds"),
    )
}

/// Build a [`ServerPostgres`] from an already-started [`PgFixture`].
///
/// Clones the fixture's real, migration-ready `WyrdPostgres` and `ValaPostgres`
/// handles. Use this wherever a test needs an [`AppState`] backed by a real
/// fixture database rather than a lazy no-op pool.
#[must_use]
pub fn server_postgres_from_fixture(fixture: &PgFixture) -> ServerPostgres {
    ServerPostgres::from_parts(
        fixture.wyrd_postgres().clone(),
        fixture.vala_postgres().clone(),
    )
}

/// Proves the test server boots on the one production resource composition.
#[cfg(test)]
mod production_composition_tests {
    use bifrost_oracle::resources::{
        BifrostResourcePolicy, BifrostRuntimeResources, ResourceSource, SystemResourceSnapshot,
    };

    use super::{BifrostRuntimeRole, ServerTarget, WyrdTestServerBuilder};

    /// Injected raw observations reach production composition unmodified.
    ///
    /// The harness supplies only raw process-visible observations and the
    /// enabled roles. Every server-minimum, shared-cap, scratch, and partition
    /// number the booted server holds must therefore equal the plan
    /// [`BifrostRuntimeResources`] derives from the same observation, proving
    /// the harness derives no allocator output of its own.
    #[test]
    fn test_server_uses_one_bifrost_composer_and_lifecycle() {
        let observation = SystemResourceSnapshot {
            memory_limit_bytes: 4 * 1024 * 1024 * 1024,
            effective_cpu: 6,
            scratch_capacity_bytes: 4 * 1024 * 1024 * 1024,
            scratch_available_bytes: 4 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        };
        let scratch = tempfile::tempdir().expect("Oracle scratch root");
        let composed = BifrostRuntimeResources::from_snapshot(
            observation,
            BifrostResourcePolicy {
                roles: [bifrost_oracle::resources::BifrostRole::Oracle]
                    .into_iter()
                    .collect(),
                process_memory_limit_bytes: None,
                server_memory_min_bytes: None,
                bifrost_memory_limit_bytes: None,
                scratch_limit_bytes: None,
                effective_cpu: None,
                scribe_workers: bifrost_oracle::resources::ScribeWorkerOverrides::default(),
                oracle_query_slot_limit: None,
                oracle_partition_scan_bytes: None,
                scratch_root: Some(scratch.path().to_owned()),
                volume_roots: None,
            },
        )
        .expect("production resource composition accepts the injected observation")
        .compose_roles()
        .expect("the production composer issues the selected role capability");

        assert!(
            composed.oracle().is_some(),
            "an Oracle node must receive its narrow Oracle capability"
        );
        assert!(
            composed.scribe().is_none(),
            "composition must not issue capabilities for unselected roles"
        );
        let sources = composed.sources();
        assert_eq!(sources.memory, ResourceSource::Injected);
        assert_eq!(sources.cpu, ResourceSource::Injected);

        let builder = WyrdTestServerBuilder::default();
        assert_eq!(builder.forge_process_role, ServerTarget::Combined);
        assert_eq!(
            builder.bifrost_roles,
            [
                BifrostRuntimeRole::Scribe,
                BifrostRuntimeRole::ForgeCoordinator,
                BifrostRuntimeRole::ForgeWorker,
                BifrostRuntimeRole::Oracle,
            ]
            .into_iter()
            .collect()
        );
        assert!(
            builder.bind_addrs.is_none(),
            "the harness must let the production server path bind and own its listeners"
        );
    }
}

/// Proves teardown settles every owned database-using task before the fixture
/// database can be released.
#[cfg(test)]
mod teardown_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::WyrdTestServer;

    /// A bound serve task that outlives the graceful drain budget is aborted
    /// and joined by `shutdown` rather than detached, so it can no longer run
    /// once the fixture database is dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_aborts_and_joins_a_serve_task_that_outlives_its_drain() {
        let aborted = Arc::new(AtomicBool::new(false));
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_stalled_drain_for_test(Arc::clone(&aborted))
                .start_bound(),
        )
        .await
        .expect("bound test server starts");

        server
            .shutdown()
            .await
            .expect("shutdown settles the server");

        assert!(
            aborted.load(Ordering::SeqCst),
            "the stalled serve task must be aborted and joined before shutdown returns"
        );
    }
}

/// Proves the retained-record cell decoder reads every text layout a query
/// plans.
#[cfg(test)]
mod cell_tests {
    use arrow::array::{StringArray, StringViewArray};

    use super::audit_cell_text;

    /// A `Utf8` column and the `Utf8View` column a SQL `CAST(... AS VARCHAR)`
    /// plans as both decode to their text, and a null cell to `None`.
    ///
    /// # Panics
    /// Panics when either layout is rejected or decodes to other text.
    #[test]
    fn text_cells_decode_from_both_string_layouts() {
        let plain = StringArray::from(vec![Some("plain"), None]);
        let view = StringViewArray::from(vec![Some("view"), None]);
        for (column, text) in [
            (&plain as &dyn arrow::array::Array, "plain"),
            (&view, "view"),
        ] {
            assert_eq!(
                audit_cell_text(column, 0).expect("text decodes"),
                Some(text.to_owned())
            );
            assert_eq!(audit_cell_text(column, 1).expect("null decodes"), None);
        }
    }
}

/// Proves the SDK test contract is exactly the three sanctioned controls.
#[cfg(test)]
mod tests;
