//! Server boot sequence for SQL-backed Wyrd runtime state.

pub mod auth;
pub mod data_root;
pub mod init;
pub mod issuer;
pub mod node_identity;

use crate::config::ForgeRuntimeConfig;
use bifrost_oracle::resources::ResourcePlan;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::components::platform::stored_secrets::StoredSecretMaintenance;
use bifrost_oracle::catalog::BifrostCatalog;
use bifrost_oracle::cluster::BifrostPeerTls;
use bifrost_oracle::cluster::{ClusterRegistry, RegisteredRole};
use bifrost_oracle::forge::{
    Forge as ForgeCoordinator, ForgeBuildConfig, ForgeClock, ForgeConfig, ForgeError,
    ForgeLeaderPeer, ForgeObjectStore, ForgeObjects, ForgeTelemetry, ForgeWorker,
    ForgeWorkerConfig,
};
use bifrost_oracle::maintenance::staging_file_channel;
use bifrost_oracle::oracle::dispatcher::{
    OraclePeerTransportDirectory, OraclePeerWorker, ReservationRegistry, TonicOraclePeerTransport,
};
use bifrost_oracle::oracle::{
    Oracle as OracleEngine, OracleBuildConfig, OracleConfig, OracleMemoryResources,
};
use bifrost_oracle::resources::{
    BifrostRole, BifrostRoleResources, BifrostRuntimeResources, OracleClassSplit,
};
use bifrost_oracle::scribe::admission::AdmissionConfig;
use bifrost_oracle::scribe::wal::{WalConfig, WalWriter};
use bifrost_oracle::scribe::{
    ScribeBuildConfig, ScribeExecutionPools, ScribeImpl, ScribeIngressCpuPool,
    ScribePersistenceConfig, ScribePersistenceCpuPool, ScribeWalIoPool,
};
use bifrost_oracle::stream_identity::{NodeId, StreamIdentity, WriterEpoch};
use secrecy::{ExposeSecret, SecretString};
use tokio_util::sync::CancellationToken;
use wyrd_auth::connections::HumanConnections;
use wyrd_auth::issuance::TokenExchangeSettings;
use wyrd_auth::mail::ApplicationMail;
use wyrd_auth::platform_login::PlatformLogin;
use wyrd_auth::platform_sessions::PlatformSessions;
use wyrd_auth::social::SocialSignIn;
use wyrd_auth_oidc::WorkloadBinding;
use wyrd_auth_verify::WyrdAuthVerifySettings;
use wyrd_kms::WyrdKms;
use wyrd_runtime::{PermissionCheck, RbacCheck};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::IssuerUrl;
use wyrd_spec::vala::api::{
    NodeId as ClusterNodeId, OracleCapabilitiesV1, QueryClass, ScribeCapabilitiesV1,
};
use wyrd_sql::OperatorPool;
use wyrd_sql::dsn::{DsnError, ResolvedDsns};
use wyrd_storage::{StorageHandle, settings::from_env as load_storage_settings};

use crate::auth::pg_resolvers::{PgIssuerResolver, PgWorkloadBindingResolver};
use crate::boot::data_root::{BifrostDataRoot, BifrostDataRootError};
use crate::components::auth::ServerAuth;
use crate::components::gateway::Gateway;
use crate::components::github::review_cache::{CodeReviewMetadata, CodeReviewObjects};
use crate::components::health::Health;
use crate::components::operators::secrets::OperatorSecrets;
use crate::config::{BifrostRuntimeRole, WorkloadBindingEntry, WyrdServerConfig};
use crate::mcp::Mcp;
use crate::oracle::{OraclePeerAuthority, PostgresPeerSecurityAudit};
use crate::postgres::ServerPostgres;
use crate::state::{
    AppState, EngineWorker, Forge, ForgeCompactionRuntime, Oracle, ProductionValidationError,
    Scribe, ScribeCoordinationRuntime, ServerSettings,
};
use crate::verification::hosted::blocks::HostedBlocks;
use crate::verification::{Verification, VerificationRuntime};

/// Cadence of the leader's Forge maintenance timer when `[forge]` sets no
/// `maintenance_interval_secs`; [`resolve_forge_config`] applies it.
const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_hours(1);
/// Bound on the advisory staging-file wake-up channel that feeds Forge
/// promotion; wake-ups are advisory, so a full channel loses no durable work.
const DEFAULT_HINT_CAPACITY: usize = 1_024;
/// Longest boot waits for the Oracle to finish startup before failing.
const ORACLE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// External process dependencies prepared before the one Bifrost composition
/// call: production builds them from the environment, and the test harness
/// from its fixtures.
pub struct BifrostExternalDependencies {
    /// Shared production PostgreSQL handles.
    pub postgres: Arc<ServerPostgres>,
    /// Shared object-storage handle.
    pub storage: Arc<StorageHandle>,
    /// This node's one Bifrost storage owner.
    ///
    /// Retained so every co-located role shares one pointer-identical owner,
    /// one request ceiling, and one shutdown, rather than each role composing
    /// its own view of the same backend.
    pub bifrost_storage: Arc<bifrost_oracle::storage::BifrostStorage>,
    /// Shared Bifrost catalog.
    pub catalog: Arc<BifrostCatalog>,
    /// One root-derived role resource graph.
    pub resources: BifrostRoleResources,
    /// One shared current-ready cluster registry.
    pub cluster: Arc<ClusterRegistry>,
    /// Stable physical node identity.
    pub node_id: ClusterNodeId,
    /// Private endpoint advertised by selected roles.
    pub advertise_addr: String,
    /// Exclusively owned local root for every Bifrost-managed path.
    pub data_root: BifrostDataRoot,
}

/// Owns resources created only when the Scribe role is selected.
struct ScribeBootParts {
    /// Recovered Scribe allocation that Gate wraps for ingest.
    scribe: Arc<ScribeImpl>,
    /// Independently fenced Scribe role registered during this boot.
    scribe_role: RegisteredRole,
}

/// Errors raised while assembling server state.
#[derive(Debug, thiserror::Error)]
pub enum ServerBootError {
    /// The serving database URLs are missing or invalid.
    #[error(transparent)]
    Postgres(#[from] DsnError),
    /// The GitHub App configuration is invalid.
    #[error(transparent)]
    Github(#[from] crate::config::ConfigError),
    /// Pool construction, schema readiness, or a SQL operation failed.
    #[error(transparent)]
    Sql(#[from] wyrd_sql::error::SqlError),
    /// Storage boot failed.
    #[error(transparent)]
    Storage(#[from] wyrd_storage::StorageError),
    /// The one local Bifrost data root could not be prepared or is owned elsewhere.
    #[error(transparent)]
    BifrostDataRoot(#[from] BifrostDataRootError),
    /// Runtime pool construction failed.
    #[error("database pool construction failed")]
    PoolConnect(#[source] sqlx::Error),
    /// Wyrd's own signing key could not be loaded or its public key derived.
    /// Boot fails closed: without a usable signing key the server cannot mint or
    /// verify Wyrd JWTs.
    #[error("WYRD_SIGNING_KEY is invalid: {0}")]
    SigningKey(String),
    /// The gateway's policy-enforcing provider transport could not be built,
    /// so no provider could be reached; boot fails instead of serving a
    /// gateway that fails every call.
    #[error("gateway provider transport could not be built: {0}")]
    GatewayTransport(String),
    /// The hosted Verifier blocks could not start: no Monty worker path was
    /// resolved or a prewarmed worker failed. Boot fails instead of serving
    /// verification that fails every execution.
    #[error("hosted Verifier blocks could not start: {0}")]
    VerificationBlocks(String),
    /// OIDC discovery for a configured trusted issuer was unavailable after the
    /// bounded retry schedule. Boot fails closed rather than starting with a
    /// silently empty registry; the message surfaces the stable
    /// `WYRD_AUTH_503_DISCOVERY_UNAVAILABLE` signal and names the offending issuer.
    #[error(
        "WYRD_AUTH_503_DISCOVERY_UNAVAILABLE: OIDC discovery failed for trusted issuer {issuer}: {message}"
    )]
    IssuerDiscoveryUnavailable {
        /// The issuer URL whose discovery could not be completed.
        issuer: String,
        /// Underlying discovery failure detail.
        message: String,
    },
    /// The configured implicit `[auth] tenant_slug` did not resolve to an active
    /// tenant at boot. Never bind issuers/bindings to a sentinel tenant.
    #[error("configured [auth] tenant_slug {slug:?} did not resolve to an active tenant")]
    TenantSlugUnresolved {
        /// The slug that failed to resolve.
        slug: String,
    },
    /// A `[[mcp.registrations]]` Card could not be loaded or the registry
    /// refused it, including a document whose content differs from the Card
    /// already registered at that identity. Boot fails closed rather than
    /// serving without a registration the operator configured.
    #[error("mcp.registrations Card {card:?} could not be registered: {reason}")]
    McpRegistration {
        /// The configured Card file.
        card: PathBuf,
        /// Why the load or the declaration failed.
        reason: String,
    },
    /// A `[[workload_bindings]]` entry is malformed (bad issuer URL) or names
    /// no active Service account, caught at boot so the server fails closed
    /// rather than starting with a binding that can never authenticate.
    #[error("workload_bindings[{index}] is invalid: {message}")]
    InvalidWorkloadBinding {
        /// Index of the offending `[[workload_bindings]]` entry.
        index: usize,
        /// What made the entry invalid.
        message: String,
    },
    /// A `[[trusted_issuers]]` entry declares human login trust. Trusted issuers
    /// are workload-only; human login is configured through the tenant OIDC
    /// connection API, so boot refuses rather than seeding trust login ignores.
    #[error(
        "trusted issuer {issuer} is principal_kind = human; trusted issuers are workload-only. \
         Configure human login through the tenant OIDC connection API \
         (PUT /v1/tenants/{{tenantKey}}/identity/oidc/candidate, then test and activate) and set \
         principal_kind = \"workload\" or remove this entry"
    )]
    HumanIssuerSeed {
        /// The configured issuer URL.
        issuer: String,
    },
    /// A configured `[[trusted_issuers]]` entry carries a client secret that
    /// could not be sealed: no `[kms]` is configured or sealing failed. Boot
    /// fails closed rather than persisting a secret in plaintext.
    #[error("trusted issuer {issuer} could not be sealed: {message}")]
    IssuerSeal {
        /// The issuer URL whose secret could not be sealed.
        issuer: String,
        /// What made sealing fail (no `[kms]`, encryption, or serialization).
        message: String,
    },
    /// `[kms]` is invalid, or absent while stored secrets exist. Boot fails
    /// closed rather than serve with an unusable facade or secrets it could
    /// never open.
    #[error("stored-secret encryption ([kms]) is unusable: {0}")]
    Kms(String),
    /// gRPC router assembly failed (e.g. missing token verifier).
    #[error(transparent)]
    Grpc(#[from] wyrd_tonic::server::GrpcError),
    /// Production-profile state validation failed.
    #[error(transparent)]
    ProductionValidation(#[from] ProductionValidationError),
    /// The supervised Forge worker could not be assembled from the shared
    /// production catalog, storage operator, and operator pool.
    #[error("Forge scheduler context is unavailable: {detail}")]
    ForgeSchedulerRequired {
        /// Missing or invalid Forge dependency detail.
        detail: String,
    },
    /// Production Card recovery requires a cross-tenant Wyrd operator pool.
    #[error(
        "WYRD_REGISTRY_500_OPERATOR_POOL_REQUIRED: production deployment requires a Wyrd operator pool for Card recovery"
    )]
    CardRecoveryPoolRequired,
    /// Forge configuration validation failed during boot.
    #[error(transparent)]
    Forge(#[from] ForgeError),
    /// Scribe WAL/runtime construction failed during boot.
    #[error("Scribe runtime construction failed: {0}")]
    Scribe(String),
    /// Oracle peer authority, audit, role, or worker construction failed.
    #[error("Oracle peer runtime construction failed: {0}")]
    OraclePeer(String),
    /// Peer mode was configured over process-local `file://` object storage.
    ///
    /// Peers read one another's committed objects, so a node-local root would
    /// let two ready members disagree about durable data.
    #[error("peer mode requires shared object storage; file:// storage is local to one process")]
    PeerLocalStorage,
    /// Startup could not ensure every canonical built-in table for every
    /// active tenant, so the server must not report ready.
    #[error(transparent)]
    BuiltinTables(#[from] Box<crate::components::platform::builtins::BuiltinTablesError>),
}

/// Resolve the operator `forge` config section into a `ForgeConfig` plus the
/// scheduler maintenance interval.
///
/// This is the single seam where the promoted operational knobs move from
/// server config into the compiled Forge limit set. Every field starts from
/// [`ForgeConfig::default`] (or [`DEFAULT_MAINTENANCE_INTERVAL`]) and is
/// overridden only when the operator supplied a value, so an empty `[forge]`
/// section yields a `ForgeConfig` byte-identical to the compiled default. The
/// resolved `ForgeConfig` is validated fail-closed downstream by
/// [`Forge::new`], which runs [`ForgeConfig::validate`] and the maintenance
/// interval check; this function performs no validation itself and never
/// panics.
fn resolve_forge_config(forge_runtime: &ForgeRuntimeConfig) -> (ForgeConfig, Duration) {
    let base = ForgeConfig::default();
    let config = ForgeConfig {
        orphan_gc_ttl: forge_runtime
            .orphan_gc_ttl_secs
            .map_or(base.orphan_gc_ttl, Duration::from_secs),
        snapshot_retention: forge_runtime.snapshot_retention(),
        orphan_gc_max_list_pages: forge_runtime
            .orphan_gc_max_list_pages
            .unwrap_or(base.orphan_gc_max_list_pages),
        orphan_gc_run_budget: forge_runtime
            .orphan_gc_run_budget_secs
            .map_or(base.orphan_gc_run_budget, Duration::from_secs),
        default_target_file_size_bytes: forge_runtime
            .target_file_size_bytes
            .unwrap_or(base.default_target_file_size_bytes),
        ..base
    };
    let maintenance_interval = forge_runtime
        .maintenance_interval_secs
        .map_or(DEFAULT_MAINTENANCE_INTERVAL, Duration::from_secs);
    (config, maintenance_interval)
}

/// Rejects a Scribe configuration whose largest expanded request exceeds the Bifrost cap.
///
/// The comparison charges nothing and creates no role share: it only proves
/// that one maximum legal expanded request can be held by the single shared
/// cap. Runtime admission charges actual bytes through the same root.
///
/// # Errors
///
/// Returns [`ServerBootError::Scribe`] when the configured expanded-data
/// ceiling exceeds the detected Bifrost cap.
fn validate_scribe_expanded_request(
    config: crate::config::ScribeRuntimeConfig,
    cap_bytes: usize,
) -> Result<(), ServerBootError> {
    let limits = config.ingest_limits();
    let required = limits.expanded_bytes();
    if required > cap_bytes {
        let shortfall = required.saturating_sub(cap_bytes);
        return Err(ServerBootError::Scribe(format!(
            "scribe configured expanded request requires {required} bytes but the detected \
             Bifrost cap provides {cap_bytes} bytes ({shortfall} bytes short). The requirement \
             scales from scribe.ingest_request_bytes = {request_bytes}. Lower \
             scribe.ingest_request_bytes to fit this node, or raise the node's memory limit \
             (WYRD_BIFROST_MEMORY_LIMIT_BYTES / the container memory limit)",
            request_bytes = limits.max_frame_bytes
        )));
    }
    Ok(())
}

/// Constructs the external dependency graph injected into Bifrost composition.
///
/// # Errors
/// Returns a boot error when Postgres readiness, storage, catalog, resource
/// detection, or volume-root preparation fails.
async fn build_bifrost_external_dependencies(
    dsns: &ResolvedDsns,
    config: &crate::config::BifrostRuntimeConfig,
    forge: &ForgeRuntimeConfig,
    target: crate::config::ServerTarget,
) -> Result<BifrostExternalDependencies, ServerBootError> {
    let data_root = BifrostDataRoot::prepare(config.data_dir())?;
    let postgres = Arc::new(ServerPostgres::connect_from_dsns(dsns).await?);
    let storage_settings = load_storage_settings()?;
    // Refused before any role row is reserved, so a misconfigured peer never
    // appears in membership, even as not-ready.
    if config.peer.is_enabled()
        && matches!(
            storage_settings.backend,
            wyrd_storage::settings::BackendConfig::Local { .. }
        )
    {
        return Err(ServerBootError::PeerLocalStorage);
    }
    let storage = StorageHandle::from_settings(storage_settings).await?;
    // A Scribe-bearing target owns durable state keyed by its own node, so it
    // reclaims the identity stored beside that state; a target with no Scribe
    // role owns no volume and is free to be a new node each incarnation.
    let node_id =
        if crate::config::BifrostRoles::for_target(target).contains(&BifrostRuntimeRole::Scribe) {
            node_identity::ScribeNodeIdentityStore::new(data_root.wal().to_path_buf())
                .load_or_create()
                .map_err(|error| ServerBootError::Scribe(error.to_string()))?
        } else {
            NodeId::generate()
        };
    // Explicit peer mode publishes its runtime-supplied address. A
    // process-local node publishes an undialable local marker and filters its
    // registry to itself, so it never selects a member it has no channel to.
    let (advertise_addr, cluster) = match config.peer.advertised_uri() {
        Some(address) => (
            address,
            ClusterRegistry::new(
                postgres.vala().clone(),
                ClusterNodeId::new(node_id.as_uuid()),
            ),
        ),
        None => (
            format!("local://{}", node_id.as_uuid()),
            ClusterRegistry::new(
                postgres.vala().clone(),
                ClusterNodeId::new(node_id.as_uuid()),
            )
            .process_local(),
        ),
    };
    let cluster = Arc::new(cluster);
    let roles = crate::config::BifrostRoles::for_target(target);
    let resource_roles = roles
        .iter()
        .map(|role| match role {
            BifrostRuntimeRole::Scribe => BifrostRole::Scribe,
            BifrostRuntimeRole::ForgeCoordinator | BifrostRuntimeRole::ForgeWorker => {
                BifrostRole::Forge
            }
            BifrostRuntimeRole::Oracle => BifrostRole::Oracle,
        })
        .collect();
    let runtime_resources = BifrostRuntimeResources::detect_with_transport_message_limit(
        config.resource_policy(
            resource_roles,
            Some(data_root.oracle_spill().to_path_buf()),
            Some(data_root.volume_roots()),
        ),
        config.scribe.ingest_request_bytes,
    )
    .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
    let resources = runtime_resources
        .compose_roles()
        .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
    // Every Bifrost consumer below sizes itself from this one plan, so an
    // operator comparing hosts reads the whole resolved configuration here.
    let plan = resources.plan();
    let sources = resources.sources();
    let overrides = config.scribe.worker_overrides();
    tracing::info!(
        effective_cpu = plan.effective_cpu,
        cpu_source = ?sources.cpu,
        memory_limit_bytes = plan.memory_limit_bytes,
        memory_source = ?sources.memory,
        server_memory_min_bytes = plan.server_memory_min_bytes,
        managed_memory_bytes = plan.managed_memory_bytes,
        bifrost_memory_cap_bytes = ?config.resources.memory_limit_bytes,
        scratch_limit_bytes = plan.scratch_limit_bytes,
        scratch_source = ?sources.scratch,
        scribe_coordination_threads = plan.scribe_workers.coordination_threads,
        scribe_ingress_cpu_threads = plan.scribe_workers.ingress_cpu_threads,
        scribe_persistence_cpu_threads = plan.scribe_workers.persistence_cpu_threads,
        explicit_coordination_threads = ?overrides.coordination_threads,
        explicit_ingress_cpu_threads = ?overrides.ingress_cpu_threads,
        explicit_persistence_cpu_threads = ?overrides.persistence_cpu_threads,
        outbox_writers = crate::scribe_outbox::SCRIBE_WRITERS,
        outbox_lanes = crate::scribe_outbox::SCRIBE_LANES,
        outbox_deliveries_per_writer = crate::scribe_outbox::FRAMES_IN_FLIGHT,
        outbox_deliveries = crate::scribe_outbox::SCRIBE_DELIVERIES,
        outbox_capacity_items = config.scribe.outbox_capacity,
        outbox_capacity_bytes = config.scribe.outbox_bytes,
        oracle_query_slot_limit = ?plan.oracle_query_slot_limit,
        "Bifrost resource configuration resolved"
    );
    // Boot order is resources -> storage owner -> catalog. The owner's cache
    // budget is a share of this node's managed memory and is allocated only for
    // an Oracle-serving target, so it cannot be resolved before the resource
    // plan exists, and the catalog cannot be built before the owner it must run
    // its Iceberg I/O through.
    let mut bifrost_storage = bifrost_oracle::storage::BifrostStorage::new(
        storage.backend_config(),
        bifrost_oracle::storage::BifrostStoragePolicy::resolve(
            config.storage.to_storage_config(),
            u64::try_from(resources.plan().managed_memory_bytes).unwrap_or(u64::MAX),
            resources.oracle().is_some(),
        )
        .map_err(|error| ServerBootError::Scribe(error.to_string()))?,
    )
    .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
    if let Some(oracle) = resources.oracle() {
        bifrost_storage = bifrost_storage
            .with_oracle_caches(&oracle.metadata())
            .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
    }
    let bifrost_storage = Arc::new(bifrost_storage);
    let catalog = Arc::new(
        BifrostCatalog::new(
            dsns.catalog().expose_secret(),
            Arc::clone(&bifrost_storage),
            postgres.vala().clone(),
        )
        .await
        .map_err(|error| ServerBootError::Scribe(error.to_string()))?
        .with_default_target_file_size_bytes(
            resolve_forge_config(forge).0.default_target_file_size_bytes,
        ),
    );
    Ok(BifrostExternalDependencies {
        postgres,
        storage,
        bifrost_storage,
        catalog,
        resources,
        cluster,
        node_id: ClusterNodeId::new(node_id.as_uuid()),
        advertise_addr,
        data_root,
    })
}

/// Composes the complete immutable Bifrost subsystem graph from injected dependencies.
///
/// # Errors
///
/// Returns [`ServerBootError`] when built-in table reconciliation, Scribe,
/// Forge, Oracle, role fencing, or request-boundary construction fails before
/// publication; a failure after the storage recorder is bound releases it, so
/// later object mutations through that storage are refused.
///
/// # Panics
///
/// Panics if a Forge compaction runtime owner built around a live runtime
/// yields no handle; construction guarantees one, so this is an invariant.
pub async fn compose_bifrost(
    inputs: crate::state::BifrostBuildInputs,
) -> Result<crate::state::ComposedBifrost, ServerBootError> {
    let crate::state::BifrostBuildInputs {
        target,
        deployment_profile,
        postgres,
        bifrost_storage,
        catalog: bifrost,
        resources: bifrost_resources,
        cluster: cluster_registry,
        token_verifier,
        peer_tls,
        config: bifrost_config,
        forge_config: forge_runtime,
        node_id,
        advertise_addr,
        data_root,
        shutdown,
        tenant_policies,
        #[cfg(feature = "test-support")]
        test_controls,
    } = inputs;
    let roles = crate::config::BifrostRoles::for_target(target);
    if roles.contains(&BifrostRuntimeRole::Scribe) {
        bifrost_config
            .scribe
            .validate()
            .map_err(ServerBootError::Scribe)?;
    }
    let postgres = Arc::new(postgres);
    let operator_pool =
        postgres
            .operator_pool()
            .ok_or_else(|| ServerBootError::ForgeSchedulerRequired {
                detail: "platform-admin operator pool is unavailable".to_owned(),
            })?;
    // Every active tenant holds the whole built-in inventory before any role
    // activates, so a table added to the inventory is backfilled on restart
    // and a failure aborts boot rather than serving a partial tenant.
    crate::components::platform::builtins::BuiltinTables::new(Arc::clone(&bifrost))
        .reconcile(&operator_pool)
        .await
        .map_err(Box::new)?;
    let scribe_config = bifrost_config.scribe;
    let resource_plan = bifrost_resources.plan();
    for (resource, value) in [
        ("effective_cpu", resource_plan.effective_cpu as f64),
        (
            "memory_limit_bytes",
            resource_plan.memory_limit_bytes as f64,
        ),
        (
            "managed_memory_bytes",
            resource_plan.managed_memory_bytes as f64,
        ),
        (
            "scratch_limit_bytes",
            resource_plan.scratch_limit_bytes as f64,
        ),
    ] {
        metrics::gauge!(crate::app::metrics::PROCESS_RESOURCE_PLAN, "resource" => resource)
            .set(value);
    }
    let scribe_workers = resource_plan.scribe_workers;
    let pod_memory_limit = resource_plan.managed_memory_bytes;
    if roles.contains(&BifrostRuntimeRole::Scribe) {
        let scribe_resources = bifrost_resources.scribe().ok_or_else(|| {
            ServerBootError::Scribe(
                "Scribe role selected without a composed Scribe capability".to_owned(),
            )
        })?;
        validate_scribe_expanded_request(
            scribe_config,
            scribe_resources.maximum_ingress_envelope_bytes(),
        )?;
    }
    let (staging_file_publisher, staging_file_inbox) = staging_file_channel(DEFAULT_HINT_CAPACITY)
        .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
    // Declared outside the Scribe block because the composed graph must never
    // reach the `Runtime` value: `ScribeBootParts` and the role structs carry a
    // `Handle` only, and this slot hands the executor straight to the single
    // `ScribeCoordinationRuntime` owner returned from this function. It is the
    // owner type from the start rather than a bare `Option<Runtime>` so that an
    // early error return from any later stage releases the executor through the
    // same non-blocking path, instead of running blocking `Runtime` drop glue on
    // this async frame.
    let mut coordination_runtime = ScribeCoordinationRuntime::new(None);
    // Same ownership rule as the coordination runtime above: declared here so an
    // early error from any later stage releases the executor without blocking.
    let mut compaction_runtime = ForgeCompactionRuntime::new(None);
    let scribe = if roles.contains(&BifrostRuntimeRole::Scribe) {
        let scribe_role = cluster_registry
            .reserve_scribe(
                &advertise_addr,
                ScribeCapabilitiesV1 {
                    tail_protocol_version: bifrost_oracle::scribe::tail_rpc::TAIL_PROTOCOL_VERSION,
                },
            )
            .await
            .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
        let stream = StreamIdentity::new(
            NodeId::new(node_id.as_uuid()),
            WriterEpoch::new(i64::try_from(scribe_role.fencing_token).map_err(|_| {
                ServerBootError::Scribe("Scribe role fence exceeds the WAL epoch range".to_owned())
            })?),
        );
        let configured_geometry = scribe_config
            .scribe_geometry(
                resolve_forge_config(&forge_runtime)
                    .0
                    .default_target_file_size_bytes,
                u64::try_from(bifrost_resources.plan().managed_memory_bytes).unwrap_or(u64::MAX),
            )
            .map_err(|error| ServerBootError::Scribe(error.to_string()))?;
        #[cfg(feature = "test-support")]
        let geometry = test_controls
            .as_ref()
            .and_then(|controls| controls.scribe_geometry)
            .unwrap_or(configured_geometry);
        #[cfg(not(feature = "test-support"))]
        let geometry = configured_geometry;
        let wal_segment_bytes = geometry.wal_segment_bytes();
        let wal = Arc::new(
            WalWriter::new(
                data_root.wal(),
                *stream.node_id.as_bytes(),
                stream.writer_epoch.as_i64(),
                WalConfig::new(wal_segment_bytes)
                    .map_err(|error| ServerBootError::Scribe(error.to_string()))?,
            )
            .map_err(|error| ServerBootError::Scribe(error.to_string()))?,
        );
        // The dedicated coordination runtime hosts every long-lived Scribe
        // coordination task: the configured shard-owner lanes plus the
        // reconciliation and persistence loops. It is deliberately separate from
        // the request runtime so a saturated ingest path cannot starve shard
        // progress, and its thread count is the resource plan's resolved
        // coordination workers. Only the `Handle` is handed to
        // consumers; the `Runtime` value itself is moved into the single
        // non-`Clone` `ScribeCoordinationRuntime` owner returned below, which must
        // outlive Scribe role drain and releases the executor without blocking.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(scribe_workers.coordination_threads)
            .thread_name_fn(|| {
                static THREAD_INDEX: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                format!(
                    "wyrd-scribe-coordination-{}",
                    THREAD_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                )
            })
            .enable_all()
            .build()
            .map_err(|error| {
                ServerBootError::Scribe(format!("coordination runtime failed: {error}"))
            })?;
        let coordination_handle = runtime.handle().clone();
        coordination_runtime = ScribeCoordinationRuntime::new(Some(runtime));
        #[cfg(feature = "test-support")]
        let wal_sync_delay = test_controls
            .as_ref()
            .map_or(Duration::ZERO, |controls| controls.scribe_wal_sync_delay);
        let execution_pools = ScribeExecutionPools::new(
            ScribeIngressCpuPool::try_new_with_capacity(scribe_workers.ingress_cpu_threads, 256)
                .map_err(|error| {
                    ServerBootError::Scribe(format!("ingress CPU pool failed: {error}"))
                })?,
            ScribePersistenceCpuPool::try_new_with_capacity(
                scribe_workers.persistence_cpu_threads,
                64,
            )
            .map_err(|error| {
                ServerBootError::Scribe(format!("persistence CPU pool failed: {error}"))
            })?,
            ScribeWalIoPool::try_new_with_capacity_and_delay(
                scribe_config.wal_io_workers(),
                256,
                {
                    #[cfg(feature = "test-support")]
                    {
                        wal_sync_delay
                    }
                    #[cfg(not(feature = "test-support"))]
                    {
                        Duration::ZERO
                    }
                },
            )
            .map_err(|error| ServerBootError::Scribe(format!("WAL IO pool failed: {error}")))?,
        );
        // Built once, not once per feature branch. The previous shape
        // duplicated every field under `test-support` and `not(test-support)`,
        // and a field added to only one of them compiles cleanly on the
        // all-features route while breaking the default-feature production
        // server. One initializer makes that divergence unrepresentable.
        // The freeze bound keeps two frozen hot-target keys waiting per
        // staging worker, so staging never idles for lack of work; a key past
        // its target beyond that stays writable until staging drains. It never
        // exceeds half the shared memory queries also use.
        let admission_defaults = AdmissionConfig {
            memory_limit_bytes: pod_memory_limit,
            immutable_limit_bytes: usize::try_from(geometry.staging_target_file_size_bytes())
                .unwrap_or(usize::MAX)
                .saturating_mul(2)
                .saturating_mul(scribe_workers.persistence_cpu_threads)
                .min(pod_memory_limit / 2),
        };
        #[cfg(feature = "test-support")]
        let admission = test_controls
            .as_ref()
            .and_then(|controls| controls.scribe_admission)
            .unwrap_or(admission_defaults);
        #[cfg(not(feature = "test-support"))]
        let admission = admission_defaults;
        // One staging worker per persistence CPU thread: a worker spends most
        // of a job outside the CPU lane (fsyncs, the staged record, the
        // manifest, the shard's acknowledgement), so fewer workers than CPU
        // threads would leave the encode lane idle while generations wait.
        let persistence = ScribePersistenceConfig::new(
            Arc::new(postgres.vala().clone()),
            64,
            scribe_workers.persistence_cpu_threads,
        )
        .with_usage_emitter_required(true)
        .with_operator_pool(postgres.operator_pool().ok_or_else(|| {
            ServerBootError::Scribe(
                "Scribe publication requires the platform operator pool".to_owned(),
            )
        })?);
        #[cfg(feature = "test-support")]
        let persistence = persistence.with_test_faults(
            test_controls
                .as_ref()
                .map_or_else(Default::default, |controls| {
                    controls.scribe_persistence_faults.clone()
                }),
        );
        let scribe = Arc::new(ScribeImpl::new_with_execution_pools(ScribeBuildConfig {
            catalog: Some(Arc::clone(&bifrost)),
            operator: Arc::clone(bifrost_storage.objects()),
            wal,
            stream,
            admission,
            coordination_runtime: coordination_handle,
            execution_pools,
            persistence: Some(persistence),
            resources: bifrost_resources.scribe().ok_or_else(|| {
                ServerBootError::Scribe(
                    "Scribe role selected without a composed Scribe capability".to_owned(),
                )
            })?,
            ingest_limits: scribe_config.ingest_limits(),
            geometry,
            staging_file_publisher: Some(staging_file_publisher),
        }));
        // A failed replay is role-local: faulting the WAL leaves Scribe
        // unready, its fence reserved but never activated, and its WAL and
        // staged files untouched for operator repair, while the other roles
        // keep serving.
        let replayed = match scribe.replay_wal_async().await {
            Ok(_) => true,
            Err(error) => {
                tracing::error!(
                    %error,
                    "Scribe WAL recovery failed; Scribe stays unready for operator repair"
                );
                scribe.wal_fault().cancel();
                false
            }
        };
        if let Err(error) = scribe.tail_service() {
            if let Err(cleanup_error) = cluster_registry.shutdown_role(scribe_role.clone()).await {
                tracing::warn!(%cleanup_error, "failed to release reserved Scribe fence after tail failure");
            }
            return Err(ServerBootError::Scribe(format!(
                "tail service failed before role activation: {error}"
            )));
        }
        // A peer-mode Scribe stays reserved but unready until its private
        // listener serves; the serving owner activates it then.
        if replayed && peer_tls.is_none() {
            if let Err(error) = cluster_registry.activate(&scribe_role).await {
                if let Err(cleanup_error) =
                    cluster_registry.shutdown_role(scribe_role.clone()).await
                {
                    tracing::warn!(%cleanup_error, "failed to release reserved Scribe fence after activation failure");
                }
                return Err(ServerBootError::Scribe(error.to_string()));
            }
            if let Err(error) = cluster_registry.refresh_snapshot().await {
                if let Err(cleanup_error) =
                    cluster_registry.shutdown_role(scribe_role.clone()).await
                {
                    tracing::warn!(%cleanup_error, "failed to release active Scribe fence after snapshot failure");
                }
                return Err(ServerBootError::Scribe(error.to_string()));
            }
        }
        Some(ScribeBootParts {
            scribe,
            scribe_role,
        })
    } else {
        None
    };

    let forge = if roles.contains(&BifrostRuntimeRole::ForgeCoordinator)
        || roles.contains(&BifrostRuntimeRole::ForgeWorker)
    {
        let (mut forge_config, maintenance_interval) = resolve_forge_config(&forge_runtime);
        forge_config.max_plan_parallelism =
            ForgeConfig::default_max_plan_parallelism(resource_plan.effective_cpu);
        #[cfg(feature = "test-support")]
        let forge_config = test_controls
            .as_ref()
            .and_then(|controls| controls.forge_config.clone())
            .unwrap_or(forge_config);
        // Query history expires physically after the window its reads honour.
        let forge_config = ForgeConfig {
            query_profile_horizon: wyrd_spec::vala::expiration::ExpirationHorizon::days(
                bifrost_config.oracle.query_profile_retention_days,
            ),
            ..forge_config
        };
        #[cfg(feature = "test-support")]
        let object_store: Arc<dyn ForgeObjectStore> = test_controls
            .as_ref()
            .and_then(|controls| controls.forge_object_store.clone())
            .unwrap_or_else(|| Arc::new(ForgeObjects::new(&bifrost_storage)));
        #[cfg(not(feature = "test-support"))]
        let object_store: Arc<dyn ForgeObjectStore> = Arc::new(ForgeObjects::new(&bifrost_storage));
        let coordinator = ForgeCoordinator::new(ForgeBuildConfig {
            resources: bifrost_resources.forge().ok_or_else(|| {
                ServerBootError::ForgeSchedulerRequired {
                    detail: "Forge role selected without a composed Forge capability".to_owned(),
                }
            })?,
            spill_root: data_root.forge_spill().to_path_buf(),
            vala: postgres.vala().clone(),
            operator_pool: operator_pool.clone(),
            catalog: {
                #[cfg(feature = "test-support")]
                {
                    test_controls
                        .as_ref()
                        .and_then(|controls| controls.forge_catalog.clone())
                        .unwrap_or_else(|| bifrost.iceberg_catalog())
                }
                #[cfg(not(feature = "test-support"))]
                {
                    bifrost.iceberg_catalog()
                }
            },
            warehouse: bifrost_oracle::catalog::warehouse_uri(bifrost_storage.backend()),
            object_store,
            hints: staging_file_inbox,
            config: forge_config,
            maintenance_interval,
            scheduler_owner: node_id.as_uuid(),
            clock: {
                #[cfg(feature = "test-support")]
                {
                    test_controls
                        .as_ref()
                        .map_or_else(ForgeClock::system, |controls| controls.forge_clock.clone())
                }
                #[cfg(not(feature = "test-support"))]
                {
                    ForgeClock::system()
                }
            },
            #[cfg(feature = "test-support")]
            completion_observer: test_controls
                .as_ref()
                .and_then(|controls| controls.forge_completion_observer.clone()),
            #[cfg(feature = "test-support")]
            scheduler_trigger: test_controls
                .as_ref()
                .map(|controls| controls.forge_scheduler_trigger.clone()),
            telemetry: Arc::new(ForgeTelemetry::new()),
        })?;
        // A peer-mode coordinator publishes its private listener with every
        // leader term, so commit notices from other replicas reach the leader.
        // A dedicated Forge worker holds dial-only credentials: it never
        // contends for a term, so its local advertise marker is never
        // published, and the same route carries its pulls and reports.
        let coordinator = Arc::new(match &peer_tls {
            Some(tls) => coordinator
                .with_leader_peer(ForgeLeaderPeer::new(advertise_addr.clone(), tls.clone())),
            None => coordinator,
        });
        // Only the Forge worker role runs admitted compaction plans, so only it
        // builds the dedicated executor. Its thread count is the resolved
        // effective CPU the same plan derived the memory budget from, rather
        // than a second CPU knob that could disagree with it.
        let worker = if roles.contains(&BifrostRuntimeRole::ForgeWorker) {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(resource_plan.effective_cpu)
                .thread_name_fn(|| {
                    static THREAD_INDEX: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    format!(
                        "wyrd-forge-compaction-{}",
                        THREAD_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    )
                })
                .enable_all()
                .build()
                .map_err(|error| {
                    ServerBootError::Forge(ForgeError::InvalidConfig {
                        detail: format!("Forge compaction runtime failed: {error}"),
                    })
                })?;
            compaction_runtime = ForgeCompactionRuntime::new(Some(runtime));
            let handle = compaction_runtime
                .handle()
                .expect("the owner was just constructed around a live runtime");
            Some(Arc::new(
                ForgeWorker::new(
                    Arc::clone(&coordinator),
                    forge_compaction_worker_config(&resource_plan, &forge_runtime),
                    node_id.as_uuid(),
                )
                .map_err(ServerBootError::Forge)?
                .on_compaction_runtime(handle),
            ))
        } else {
            None
        };
        Some(Arc::new(Forge::new(
            roles
                .contains(&BifrostRuntimeRole::ForgeCoordinator)
                .then_some(coordinator),
            worker,
            shutdown.clone(),
            node_id,
        )))
    } else {
        None
    };

    // The one process membership poller: every role, the forwarder, and the
    // Scribe outbox read this registry, and it outlives their drain.
    let membership_poller = Arc::clone(&cluster_registry).start_snapshot_poller();
    // The one process Card registry reader: Gate describes public frames and
    // the outbox its trusted frames through the same descriptor cache.
    let cards = bifrost_oracle::gate::attribution::CardRegistry::new(postgres.wyrd().clone());
    // The one process Scribe outbox: Gate, Oracle, peer security, every
    // request-path decision, gateway capture, and Verifier results stage on
    // it. It submits to the local Scribe, else to a peer Scribe, in frames
    // that fit the configured Scribe request ceiling, and charges what it
    // holds to the process memory ledger.
    let scribe_outbox = crate::scribe_outbox::ScribeSink::bounded_outbox(
        crate::scribe_outbox::ScribeRoute::select(
            scribe.as_ref().map(|parts| &parts.scribe),
            &cluster_registry,
            peer_tls.as_ref(),
            Some(cards.clone()),
        ),
        scribe_config.ingest_request_bytes,
        wyrd_runtime::outbox::OutboxLimits {
            items: scribe_config.outbox_capacity,
            bytes: scribe_config.outbox_bytes,
        },
        Some(postgres.wyrd().clone()),
        Some(bifrost_resources.process().memory()),
    );
    // Every confirmed Bifrost object effect is recorded on the outbox from
    // here on, before any role writes; standalone storage binds when the
    // application state is assembled. A composition that fails after this
    // releases the binding, as shutdown does, so the outbox's sink does not
    // keep the storage owner alive.
    let recorder = bifrost_storage.recorder().clone();
    recorder.bind(Arc::new(Arc::clone(&scribe_outbox)));
    let composed = async {
        let scribe = if let Some(parts) = scribe {
            parts.scribe.set_usage_emitter(Arc::new(
                crate::components::usage::projector::ScribeUsageEmitter::new(Arc::clone(
                    &scribe_outbox,
                )),
            ));
            let ingress_observer: Arc<dyn bifrost_oracle::usage::IngressBudgetObserver> =
                Arc::clone(tenant_policies.ingress_budget()) as _;
            parts.scribe.set_ingress_observer(ingress_observer);
            let fragment_security_audit = Arc::new(
                crate::oracle::PostgresPeerSecurityAudit::try_new(
                    &postgres,
                    Arc::clone(&scribe_outbox),
                )
                .await
                .map_err(|error| ServerBootError::Scribe(error.to_string()))?,
            );
            let fragment_authority = Arc::new(crate::oracle::OraclePeerAuthority::new(
                fragment_security_audit.clone(),
            ));
            Some(Arc::new(Scribe::new(crate::state::ScribeBuildInputs {
                ingest: parts.scribe,
                catalog: Arc::clone(&bifrost),
                resources: bifrost_resources.scribe().ok_or_else(|| {
                    ServerBootError::Scribe(
                        "selected Scribe role has no root-derived resource capability".to_owned(),
                    )
                })?,
                cluster: Arc::clone(&cluster_registry),
                registered_role: parts.scribe_role,
                fragment_verifier: fragment_authority,
                fragment_security_audit,
                process_drain: shutdown.clone(),
                activated: peer_tls.is_none(),
            })))
        } else {
            None
        };
        let oracle = OracleRoleBuilder {
            postgres: Arc::clone(&postgres),
            catalog: Arc::clone(&bifrost),
            resources: bifrost_resources.clone(),
            config: &bifrost_config,
            target,
            deployment_profile,
            cluster: Arc::clone(&cluster_registry),
            node_id,
            advertise_addr: &advertise_addr,
            peer_tls: peer_tls.clone(),
            local_scribe: scribe.clone(),
            audit: Arc::clone(&scribe_outbox),
            shutdown: shutdown.clone(),
        }
        .build()
        .await?;
        let forwarding_audit = Arc::new(
            PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&scribe_outbox))
                .await
                .map_err(|error| ServerBootError::OraclePeer(error.to_string()))?,
        );
        let forwarding_authority = Arc::new(OraclePeerAuthority::new(forwarding_audit));
        let query_controls = oracle.as_ref().map_or_else(
            || {
                crate::oracle::RunningQueryControls::new(
                    None,
                    Arc::new(crate::oracle::OracleLifecycleTransport::new(
                        Arc::clone(&cluster_registry),
                        node_id,
                        peer_tls.clone(),
                    )),
                    Arc::clone(&cluster_registry),
                )
            },
            |runtime| runtime.query_controls().clone(),
        );
        let query_forwarder = Arc::new(crate::oracle::ReadyOracleForwarder::new(
            crate::oracle::ReadyOracleForwarderInputs {
                cluster: Arc::clone(&cluster_registry),
                local_oracle: oracle.as_ref().map(|runtime| Arc::clone(runtime.engine())),
                local_node_id: node_id,
                local_fence: oracle
                    .as_ref()
                    .map(|runtime| runtime.registered_role().fencing_token),
                tls: peer_tls,
                authority: forwarding_authority,
                config: OracleConfig {
                    default_deadline: bifrost_config.oracle.default_query_deadline(),
                    max_deadline: bifrost_config.oracle.max_query_deadline(),
                    ..OracleConfig::default()
                },
                workloads: bifrost_resources.process().workloads().clone(),
            },
        ));
        let interceptor =
            bifrost_oracle::gate::auth::ingest_auth_interceptor(Arc::clone(&token_verifier));
        let ingest_limits = scribe_config.ingest_limits();
        let gate = match scribe.as_ref() {
            Some(runtime) => bifrost_oracle::gate::Gate::with_scribe(
                Arc::clone(runtime.ingest()),
                interceptor,
                ingest_limits,
            ),
            None => bifrost_oracle::gate::Gate::without_scribe(interceptor, ingest_limits),
        }
        .with_query_dispatch(
            Arc::clone(&query_forwarder) as Arc<dyn bifrost_oracle::oracle::OracleQueryDispatch>
        )
        .with_audit(Arc::clone(&scribe_outbox))
        .with_card_registry(cards)
        .with_ingress_admission(tenant_policies.ingress_admission(operator_pool.clone()));
        let bulk_ingest = Arc::new(bifrost_oracle::bulk::BulkIngest::new(
            Arc::clone(&bifrost),
            bifrost_resources.bulk_memory_pool(),
            Arc::clone(&scribe_outbox) as Arc<dyn bifrost_oracle::gate::GateAudit>,
            bifrost_oracle::bulk::BulkIngestConfig::default(),
        ));
        Ok::<_, ServerBootError>(crate::state::ComposedBifrost {
            bifrost: crate::state::Bifrost::assembled(crate::state::BifrostComposition {
                gate,
                scribe,
                forge,
                oracle,
                bulk_ingest: Some(bulk_ingest),
                bifrost_storage,
                transport: bifrost_resources.transport_admission(),
                token_verifier,
                query_forwarder: Some(query_forwarder),
                query_controls: Some(query_controls),
                scribe_outbox,
                membership_poller,
                #[cfg(feature = "test-support")]
                resources: Some(bifrost_resources.clone()),
            }),
            coordination_runtime,
            compaction_runtime,
            data_root,
        })
    }
    .await;
    if composed.is_err() {
        recorder.release();
    }
    composed
}

/// Derives one Forge worker's local compaction-admission bounds.
///
/// Every bound comes from values the immutable [`ResourcePlan`] already
/// resolved, so a node cannot admit compaction work its own resource plan did
/// not reserve. Memory is not bounded here: each rewrite charges the shared
/// governor through its own pool. Running parallelism is one unit per
/// effective CPU (`effective_cpu.max(1)`), and waiting parallelism is roomy
/// (`(effective_cpu × 16).max(64)`) so all `BinPack` plans of a compaction
/// attempt fit in the pending queue without rejection while earlier plans run
/// within the pod's CPU and memory budget. Tenant fairness is unrelated to
/// either and stays with the SQL fair claim.
fn forge_compaction_worker_config(
    plan: &ResourcePlan,
    forge_runtime: &ForgeRuntimeConfig,
) -> ForgeWorkerConfig {
    let max_task_parallelism = u32::try_from(plan.effective_cpu).unwrap_or(u32::MAX).max(1);
    let pending_task_parallelism = u32::try_from(plan.effective_cpu.saturating_mul(16).max(64))
        .unwrap_or(u32::MAX)
        .max(max_task_parallelism);
    ForgeWorkerConfig {
        per_tenant_active_cap: forge_runtime.resolved_per_tenant_active_cap(),
        max_task_parallelism,
        pending_task_parallelism,
        ..ForgeWorkerConfig::default()
    }
}

/// Build the bounded Forge worker future shared by embedded and worker roles.
///
/// The bounded worker's local compaction parallelism comes from its own
/// admission queue, sized once at composition from the immutable resource plan.
/// This entry point only supervises the resulting single event loop.
///
/// The process supervisor calls this again to replace a failed instance. Every
/// call clones the one boot-composed worker, so the replacement carries the
/// same boot-resolved owner identity a process restart would, and its startup
/// recovery reclaims lapsed claims and reconciles Prepared attempts exactly as
/// after a restart. The failed instance cannot act again: its loop has
/// returned only after joining its own plan runners and claim heartbeats, and
/// a reclaimed claim renews and settles only under its new attempt.
///
/// # Errors
/// Returns [`ServerBootError::ForgeSchedulerRequired`] when Forge is absent or
/// [`ServerBootError::Forge`] when the requested worker bound or per-tenant cap
/// is invalid.
pub fn spawn_forge_worker(
    state: &AppState,
    shutdown: CancellationToken,
) -> Result<impl Future<Output = Result<(), ForgeError>> + Send + 'static + use<>, ServerBootError>
{
    let forge = state
        .bifrost
        .forge()
        .ok_or_else(|| ServerBootError::ForgeSchedulerRequired {
            detail: "Bifrost target has no retained Forge worker".to_owned(),
        })?;
    let worker =
        forge
            .worker()
            .cloned()
            .ok_or_else(|| ServerBootError::ForgeSchedulerRequired {
                detail: "Bifrost target has no retained Forge worker".to_owned(),
            })?;
    // The readiness handle is the state's, so `/readyz` observes the loop's
    // current bit rather than a value copied at boot.
    let readiness = forge.worker_readiness();
    Ok(async move { worker.as_ref().clone().run(shutdown, readiness).await })
}

/// One booted server state paired with the coordination-runtime owner it needs.
///
/// [`AppState::start`] produces two values with different ownership rules: the
/// cloneable [`AppState`] handed to every route, and the single non-`Clone`
/// [`ScribeCoordinationRuntime`]. Returning them as one named value keeps the
/// caller from publishing the state while silently dropping the executor that
/// runs the Scribe shard lanes behind it.
pub struct BootedServer {
    /// Process-wide handle registry published to routes and lifecycle owners.
    pub state: AppState,
    /// Sole owner of the dedicated Scribe coordination runtime.
    ///
    /// Must be dropped only after the Bifrost graph has drained — in the server
    /// process that is after `BoundServer::run` returns.
    pub coordination_runtime: ScribeCoordinationRuntime,
    /// Sole owner of the dedicated Forge compaction runtime.
    ///
    /// Must be dropped only after Forge worker supervision drains, so an
    /// admitted plan runner is never abandoned between writing its outputs and
    /// Preparing its operation.
    pub compaction_runtime: ForgeCompactionRuntime,
    /// Exclusive owner of the local Bifrost data root.
    ///
    /// Held for the life of the process so no second replica can open this
    /// node's WAL identity while it runs.
    pub data_root: BifrostDataRoot,
    /// Engine-owned background work the caller's supervisor runs until the
    /// state's shutdown token is cancelled; see [`AppState::start`].
    pub workers: Vec<EngineWorker>,
}

/// Emit pre-telemetry warnings for relaxed config that is still safe to run.
///
/// Production-profile rejection lives in `WyrdServerConfig::validate()` and runs
/// before this function. By the time we reach `production_guards`, any violating
/// production config has already returned `ConfigError::Invalid`. This function
/// only surfaces development-profile warnings for the same signals so an operator
/// running a relaxed dev profile sees them on stderr.
pub fn production_guards(config: &WyrdServerConfig) {
    if config.deployment_profile.is_production() {
        return;
    }
    if config.grpc.reflection_enabled {
        tracing::warn!("grpc.reflection_enabled=true in development profile");
    }
}

/// Everything [`AppState::start`] composes the process from besides its
/// configuration: the dependency graph, key material, and the engine
/// settings the test harness substitutes.
pub struct StartInputs {
    /// External dependencies Bifrost and the state compose over.
    pub dependencies: BifrostExternalDependencies,
    /// Wyrd workload signing key PEM; see [`resolve_signing_key`].
    pub signing_key: SecretString,
    /// Deployment stored-secret facade, or `None` without `[kms]`.
    pub kms: Option<Arc<WyrdKms>>,
    /// Token verification settings shared by request and external
    /// verification.
    pub verify_settings: WyrdAuthVerifySettings,
    /// Token exchange settings issuance applies.
    pub token_exchange: TokenExchangeSettings,
    /// Permission check every authorization decision runs through; an
    /// extending deployment substitutes its own.
    pub permission_check: Arc<dyn PermissionCheck>,
    /// Private peer-plane TLS identity, present only in peer mode.
    pub peer_tls: Option<BifrostPeerTls>,
    /// The `wyrd-server` executable the hosted Python sandbox spawns as its
    /// worker.
    pub worker: PathBuf,
    /// Reads this process's allocator commitment for the pressure sampler;
    /// only the binary owning the global allocator can supply it, and an
    /// embedder that cannot returns zero.
    pub parent_committed: fn() -> u64,
    /// Deterministic Bifrost controls of a test server.
    #[cfg(feature = "test-support")]
    pub bifrost_test_controls: Option<crate::state::BifrostTestControls>,
    /// Test-tier controls of a test server; defaults to production behavior.
    #[cfg(feature = "test-support")]
    pub test_hooks: crate::state::TestHooks,
}

impl StartInputs {
    /// The production inputs for `config`: dependencies from the
    /// environment's DSNs and storage settings, the configured key material,
    /// default auth settings and RBAC, and this executable as the sandbox
    /// worker, whose allocator commitment `parent_committed` reads.
    ///
    /// # Errors
    /// Returns [`ServerBootError`] when the database URLs, storage, catalog,
    /// resource detection, data root, `[kms]` or signing key, or peer TLS
    /// bundle is invalid or unavailable, or this executable's path is not
    /// available.
    pub async fn production(
        config: &WyrdServerConfig,
        parent_committed: fn() -> u64,
    ) -> Result<Self, ServerBootError> {
        let dsns = ResolvedDsns::from_env()?;
        let dependencies =
            build_bifrost_external_dependencies(&dsns, &config.bifrost, &config.forge, config.role)
                .await?;
        Ok(Self {
            dependencies,
            signing_key: resolve_signing_key(config)?,
            kms: build_kms(config)?,
            verify_settings: WyrdAuthVerifySettings::default(),
            token_exchange: TokenExchangeSettings::default(),
            permission_check: Arc::new(RbacCheck),
            peer_tls: build_bifrost_peer_tls(&config.bifrost.peer)?,
            worker: std::env::current_exe().map_err(|error| {
                ServerBootError::VerificationBlocks(format!(
                    "cannot locate this executable: {error}"
                ))
            })?,
            parent_committed,
            #[cfg(feature = "test-support")]
            bifrost_test_controls: None,
            #[cfg(feature = "test-support")]
            test_hooks: crate::state::TestHooks::default(),
        })
    }
}

impl AppState {
    /// Compose and validate the process state from `config` and `inputs`,
    /// the one startup path production and the test harness share.
    ///
    /// Builds auth, composes Bifrost (activating its roles), then the login,
    /// gateway, verification, MCP, and health owners; seeds configured
    /// federation, rewraps sealed secrets, validates the production posture,
    /// and verifies Operator tenant keys. The returned
    /// [`BootedServer::workers`] are the engine-owned refresh listeners and
    /// verification runtime the caller's supervisor must run until shutdown.
    ///
    /// # Errors
    /// Returns [`ServerBootError`] when auth handles, Bifrost composition,
    /// the gateway, hosted Verifier blocks, Operator keys, federation
    /// seeding, the sealed-secret check, production validation, or Operator
    /// key verification fails. Every failure after Bifrost composition
    /// releases the roles it activated before returning.
    pub async fn start(
        config: &WyrdServerConfig,
        inputs: StartInputs,
    ) -> Result<BootedServer, ServerBootError> {
        let StartInputs {
            dependencies,
            signing_key,
            kms,
            verify_settings,
            token_exchange,
            permission_check,
            peer_tls,
            worker,
            parent_committed,
            #[cfg(feature = "test-support")]
            bifrost_test_controls,
            #[cfg(feature = "test-support")]
            test_hooks,
        } = inputs;
        let shutdown = CancellationToken::new();
        let mut auth = install_auth(
            dependencies.postgres.as_ref(),
            config,
            &signing_key,
            kms.clone(),
            verify_settings,
        )?;
        auth.token_exchange_settings = token_exchange;
        auth.permission_check = permission_check;
        let verifier = auth
            .token_verifier
            .clone()
            .ok_or_else(|| ServerBootError::Scribe("Gate requires a token verifier".to_owned()))?;
        #[cfg(feature = "test-support")]
        if test_hooks.omit_token_verifier {
            auth.token_verifier = None;
        }
        let process = dependencies.resources.process();
        let tenant_policies = Arc::<crate::components::tenant_policy::TenantPolicies>::default();
        let crate::state::ComposedBifrost {
            bifrost,
            coordination_runtime,
            compaction_runtime,
            data_root,
        } = compose_bifrost(crate::state::BifrostBuildInputs {
            target: config.role,
            deployment_profile: config.deployment_profile,
            postgres: dependencies.postgres.as_ref().clone(),
            bifrost_storage: dependencies.bifrost_storage,
            catalog: dependencies.catalog,
            resources: dependencies.resources,
            cluster: dependencies.cluster,
            token_verifier: verifier,
            peer_tls,
            config: config.bifrost.clone(),
            forge_config: config.forge,
            node_id: dependencies.node_id,
            advertise_addr: dependencies.advertise_addr,
            data_root: dependencies.data_root,
            shutdown: shutdown.clone(),
            tenant_policies: Arc::clone(&tenant_policies),
            #[cfg(feature = "test-support")]
            test_controls: bifrost_test_controls,
        })
        .await?;
        if config.telemetry.self_collect_server_traces
            && let Some(replica) = bifrost.node_id()
        {
            bifrost.attach_diagnostics(
                crate::components::platform::telemetry::DiagnosticWriter::new(replica, config.role),
            );
        }
        attach_human_logins(
            &mut auth,
            &dependencies.postgres,
            &bifrost,
            config,
            kms.clone(),
        );
        let owners = async {
            let gateway = Gateway::from_config(
                config.gateway.clone(),
                config.deployment_profile,
                kms.clone(),
            )?;
            let blocks = if config.verification.enabled && config.role.serves_verifiers() {
                Some(
                    HostedBlocks::start(
                        worker,
                        config.verification.limits,
                        &process,
                        data_root.verification_scratch().to_path_buf(),
                    )
                    .await
                    .map_err(|error| ServerBootError::VerificationBlocks(error.to_string()))?,
                )
            } else {
                None
            };
            let verification = Verification::new(
                dependencies.postgres.wyrd().clone(),
                Arc::clone(bifrost.scribe_outbox()),
                blocks,
                OperatorSecrets::new(kms.clone()),
                config.verification.runtime.execution_timeout,
            );
            let github = config
                .github
                .resolve(config.deployment_profile.is_production())?
                .map(|settings| {
                    Arc::new(crate::components::github::GithubApp::new(
                        settings,
                        config.deployment_profile.screened_http(),
                        CodeReviewObjects::new(Arc::clone(&dependencies.storage)),
                        CodeReviewMetadata::new(Arc::clone(&dependencies.postgres)),
                    ))
                });
            Ok::<_, ServerBootError>((gateway, verification, github))
        };
        let (gateway, verification, github) = match owners.await {
            Ok(owners) => owners,
            Err(error) => {
                rollback_roles(&bifrost).await;
                return Err(error);
            }
        };
        let platform_telemetry = match config.platform_metrics.endpoint().and_then(|url| {
            crate::components::platform::telemetry::PlatformTelemetry::new(
                url.as_ref(),
                config.platform_metrics.bearer_token.clone(),
                config.telemetry.operator_sample_ratio().unwrap_or_default(),
                config.telemetry.trace_filter.clone(),
                config.telemetry.self_collect_server_traces,
            )
            .map_err(|message| crate::config::ConfigError::Invalid { message })
        }) {
            Ok(telemetry) => telemetry,
            Err(error) => {
                rollback_roles(&bifrost).await;
                return Err(error.into());
            }
        };
        let state = Self::assembled(crate::state::AppStateInner {
            settings: ServerSettings {
                deployment_profile: config.deployment_profile,
                role: config.role,
                limits: config.limits.into_state(),
                query_profile_retention: config.bifrost.oracle.query_profile_retention(),
            },
            external_mcp: crate::mcp::external::ExternalMcp::new(
                Arc::clone(&dependencies.postgres),
                verification.operator_secrets().clone(),
                config.deployment_profile.screened_http(),
                config.mcp.network.private_origins.clone(),
            ),
            postgres: dependencies.postgres,
            storage: dependencies.storage,
            bifrost,
            auth,
            gateway,
            tenant_policies,
            resources: process.clone(),
            verification,
            mcp: Mcp::default(),
            platform_telemetry,
            github,
            health: Health::default(),
            shutdown_token: shutdown,
            #[cfg(feature = "test-support")]
            test_hooks,
        });
        if let Err(error) = state.validate_startup(config, kms).await {
            rollback_roles(&state.bifrost).await;
            return Err(error);
        }
        let mut workers = state.engine_workers(config);
        let workloads = state.resources.workloads().clone();
        let stop = state.shutdown_token.clone();
        workers.push((
            "process_pressure",
            Box::pin(async move {
                stop.run_until_cancelled(workloads.sample_every(parent_committed))
                    .await;
            }),
        ));
        Ok(BootedServer {
            state,
            coordination_runtime,
            compaction_runtime,
            data_root,
            workers,
        })
    }

    /// The startup steps that need the assembled state: seed configured
    /// federation, refuse stored secrets a keyless deployment cannot open,
    /// and validate the
    /// production posture.
    ///
    /// # Errors
    /// Returns the first failing step's [`ServerBootError`].
    async fn validate_startup(
        &self,
        config: &WyrdServerConfig,
        kms: Option<Arc<WyrdKms>>,
    ) -> Result<(), ServerBootError> {
        seed_federation(&self.postgres, config, kms.as_deref()).await?;
        register_mcp_cards(self, config).await?;
        refuse_unopenable_secrets(self.postgres.operator_pool(), kms.as_deref()).await?;
        self.production_validate()
            .map_err(ServerBootError::ProductionValidation)
    }

    /// The engine-owned background work this process runs until shutdown:
    /// each owner's cache invalidation listener where its cache serves, and
    /// the queued verification runtime of a target that runs queued work with
    /// verification enabled, its drain grace clipped inside the server's
    /// shutdown budget. A `direct` target never claims queued executions.
    fn engine_workers(&self, config: &WyrdServerConfig) -> Vec<EngineWorker> {
        let postgres = self.postgres.wyrd();
        let shutdown = &self.shutdown_token;
        let mut workers: Vec<EngineWorker> = self
            .bifrost
            .refresh_worker(shutdown.clone())
            .into_iter()
            .collect();
        if !config.role.serves_api() {
            return workers;
        }
        workers.push(self.auth.refresh_worker(
            postgres,
            shutdown.clone(),
            Arc::clone(self.gateway.api_keys()),
        ));
        workers.extend(self.auth.maintenance_worker(shutdown.clone()));
        workers.extend(self.auth.directory_worker(postgres, shutdown.clone()));
        workers.push(self.gateway.refresh_worker(postgres, shutdown.clone()));
        workers.extend(self.tenant_policies.refresh_worker(self, shutdown.clone()));
        workers.extend(self.verification.refresh_worker(postgres, shutdown.clone()));
        #[cfg(feature = "test-support")]
        let held = self.test_hooks.hold_verification_runner;
        #[cfg(not(feature = "test-support"))]
        let held = false;
        if config.verification.enabled
            && config.role.runs_queued()
            && !held
            && let Some(runtime) = VerificationRuntime::builder(self)
                .limits(
                    config
                        .verification
                        .runtime
                        .within_server_drain(Duration::from_millis(config.shutdown.drain_ms)),
                )
                .build()
        {
            let shutdown = shutdown.clone();
            workers.push((
                "verification_runtime",
                Box::pin(async move { runtime.run(shutdown).await }),
            ));
        }
        workers
    }
}

/// Tear down Bifrost roles after a startup stage past composition fails.
///
/// Oracle and Scribe fences are activated during composition. This reuses
/// their normal owner/registry shutdown phases with an already-expired
/// deadline, ensuring cancellation and retained-task abort happen without
/// granting a second cleanup budget.
async fn rollback_roles(bifrost: &crate::state::Bifrost) {
    let deadline = std::time::Instant::now();
    bifrost.begin_shutdown();
    if bifrost.shutdown(deadline).await.is_err() {
        bifrost.abort();
    }
}

/// Resolves the north-south Wyrd workload signing authority used by auth.
///
/// Development may generate an ephemeral key so the default mixed-role server
/// still issues real tokens. Production requires configured key material and
/// never falls back to an ephemeral authority. This key never authorizes a
/// Bifrost peer operation; peers are admitted by the cluster mTLS identity.
///
/// # Errors
///
/// Returns [`ServerBootError::SigningKey`] when production has no configured
/// key or development cannot generate an ephemeral Ed25519 key.
fn resolve_signing_key(config: &WyrdServerConfig) -> Result<SecretString, ServerBootError> {
    if let Some(signing_key) = &config.auth.signing_key {
        return Ok(signing_key.clone());
    }
    if config.deployment_profile.is_production() {
        return Err(ServerBootError::SigningKey(
            "no signing key configured (set WYRD_SIGNING_KEY_FILE or WYRD_SIGNING_KEY_PEM)"
                .to_owned(),
        ));
    }
    let ephemeral = wyrd_auth_issue::IssuingKey::generate_ephemeral_pem()
        .map_err(|error| ServerBootError::SigningKey(error.to_string()))?;
    tracing::warn!(
        "APP_ENV=development and no signing key configured; generated an EPHEMERAL \
         workload signing key. Tokens will not survive a restart and this key \
         must never be used in production."
    );
    Ok(ephemeral)
}

/// Prove a deployment without `[kms]` stores no secret it could not open.
///
/// Boot never moves stored envelopes: activating a wrapping key changes only
/// where new secrets are sealed, and a platform administrator moves stored
/// ones with an explicit maintenance pass. With `[kms]` configured this does
/// nothing. Without it, any stored envelope in any store fails boot before
/// readiness, because the server could never open it. Production boot and the
/// test harness both call this, so they behave identically. Skipped when no
/// cross-tenant operator pool is configured, since nothing can be read.
///
/// # Errors
/// Returns [`ServerBootError::Kms`] when no `[kms]` is configured and any
/// stored secret exists, or the stores cannot be read to prove there is none.
pub async fn refuse_unopenable_secrets(
    operator: Option<OperatorPool>,
    kms: Option<&WyrdKms>,
) -> Result<(), ServerBootError> {
    let (Some(operator), None) = (operator, kms) else {
        return Ok(());
    };
    match StoredSecretMaintenance::new(operator, None)
        .holds_envelopes()
        .await
    {
        Ok(false) => Ok(()),
        Ok(true) => Err(ServerBootError::Kms(
            "stored secrets exist but no [kms] is configured; configure the [kms] \
             keys they were sealed under"
                .to_owned(),
        )),
        Err(error) => Err(ServerBootError::Kms(format!(
            "stored secrets could not be checked with no [kms] configured: {error}"
        ))),
    }
}

/// Build Wyrd's own auth handles: resolvers, issuing key, and verifiers
/// under `verify_settings` (fails closed in production without a key), with
/// default exchange settings, RBAC, and no login owners yet.
///
/// # Errors
/// Returns [`ServerBootError::SigningKey`] when production profile lacks a
/// signing key, or when key material is invalid, and a configuration error
/// when `WYRD_PUBLIC_URL` is not a valid origin.
fn install_auth(
    postgres: &ServerPostgres,
    config: &WyrdServerConfig,
    signing_key: &SecretString,
    kms: Option<Arc<WyrdKms>>,
    verify_settings: WyrdAuthVerifySettings,
) -> Result<ServerAuth, ServerBootError> {
    // Postgres is the single source of issuer/binding resolution. Both resolvers
    // are always attached; an empty config simply means the tenant federates no
    // issuers and binds no workloads, which they resolve as empty results. The
    // issuer resolver also feeds the issuance-side external (foreign-OIDC)
    // verifier so federated tokens can be exchanged for Wyrd tokens.
    let issuer_resolver = Arc::new(PgIssuerResolver::new(postgres.wyrd().clone(), kms.clone()));
    let binding_resolver = Arc::new(PgWorkloadBindingResolver::new(postgres.wyrd().clone()));

    let handles = crate::boot::auth::build_auth_handles(
        signing_key,
        Arc::clone(&issuer_resolver),
        config.deployment_profile.screened_http(),
        verify_settings,
    )?;

    Ok(ServerAuth {
        issuing_key: Some(handles.issuing_key),
        token_verifier: Some(handles.token_verifier),
        external_verifier: Some(handles.external_verifier),
        trusted_issuer_resolver: Some(Arc::clone(&issuer_resolver)),
        workload_binding_resolver: Some(binding_resolver),
        human_connections: None,
        platform_login: None,
        kms,
        trusted_ingress: config
            .http
            .trusted_ingress()
            .expect("invariant: configuration validation resolved [http] trusted ingress"),
        public_origin: config.http.public_origin()?,
        ..ServerAuth::default()
    })
}

/// Attach the human and platform login owners to `auth`.
///
/// Both owners stage their decisions on the process Scribe outbox, which
/// exists only once [`compose_bifrost`] built `bifrost`, so they are attached
/// here rather than in [`install_auth`]. One owner of each serves every
/// login, so its provider cache outlives a request. Platform login needs the
/// cross-tenant boundary and an issuing key; without either it stays unset.
/// Shared social sign-in needs only the cross-tenant boundary.
///
/// # Panics
/// Panics when `[social]` does not resolve, which configuration validation
/// already refused before boot.
fn attach_human_logins(
    auth: &mut ServerAuth,
    postgres: &ServerPostgres,
    bifrost: &crate::state::Bifrost,
    config: &WyrdServerConfig,
    kms: Option<Arc<WyrdKms>>,
) {
    auth.human_connections = Some(HumanConnections::new(
        postgres.wyrd().clone(),
        kms.clone(),
        config.deployment_profile.screened_http(),
        Arc::clone(bifrost.scribe_outbox()) as _,
    ));
    auth.application_mail = postgres
        .operator_pool()
        .map(|pool| ApplicationMail::new(pool, kms.clone()));
    auth.social_sign_in = postgres.operator_pool().map(|pool| {
        SocialSignIn::new(
            pool,
            kms.clone(),
            config.deployment_profile.screened_http(),
            config
                .social
                .resolve(config.deployment_profile.is_production())
                .expect("invariant: configuration validation resolved [social]"),
        )
    });
    auth.platform_login =
        postgres
            .operator_pool()
            .zip(auth.issuing_key.clone())
            .map(|(pool, issuing_key)| {
                PlatformLogin::new(
                    pool.clone(),
                    kms,
                    Arc::new(PlatformSessions::new(
                        pool,
                        issuing_key,
                        Arc::clone(bifrost.scribe_outbox()) as _,
                    )),
                    config.deployment_profile.screened_http(),
                )
            });
}

/// Builds and registers the local Oracle role after security dependencies verify.
///
/// The exact system sentinel and signing authority are checked before the
/// Oracle role advertises readiness. Development and production use the exact
/// same signing authority already selected for the server auth surface.
///
/// # Errors
///
/// Returns [`ServerBootError::OraclePeer`] when the sentinel, signing key,
/// memory owner, Redux storage adapter, role registration, or snapshot refresh
/// is unavailable. No peer service is attached on partial construction.
/// Owns Oracle construction, activation, publication, and rollback for one boot.
///
/// All dependencies are retained by this owner until activation succeeds, so
/// every partial failure follows the same fenced-role cleanup path.
struct OracleRoleBuilder<'a> {
    /// Shared production PostgreSQL handles.
    postgres: Arc<ServerPostgres>,
    /// Shared Bifrost catalog used by persisted providers.
    catalog: Arc<BifrostCatalog>,
    /// Root-derived selected-role resource graph.
    resources: BifrostRoleResources,
    /// Validated Bifrost configuration borrowed for this activation.
    config: &'a crate::config::BifrostRuntimeConfig,
    /// Closed process target controlling Oracle selection.
    target: crate::config::ServerTarget,
    /// Deployment posture used for remote TLS validation.
    deployment_profile: crate::config::DeploymentProfile,
    /// Cluster registry owning the role fence and readiness publication.
    cluster: Arc<ClusterRegistry>,
    /// Stable node identity advertised to peer services.
    node_id: ClusterNodeId,
    /// Bound endpoint published in cluster membership.
    advertise_addr: &'a str,
    /// Cluster mTLS identity; present only in peer mode, where it is the sole
    /// trust boundary for every private call this Oracle sends or receives.
    peer_tls: Option<BifrostPeerTls>,
    /// Co-located Scribe a process-local Oracle lists and reads in-process.
    local_scribe: Option<Arc<crate::state::Scribe>>,
    /// Process Scribe outbox for the leader's read decisions and tenant refusals.
    audit: Arc<crate::scribe_outbox::ScribeOutbox>,
    /// One process-wide shutdown token injected into every Oracle owner.
    shutdown: CancellationToken,
}

impl OracleRoleBuilder<'_> {
    /// Constructs the combined fenced API-serving follower without publishing a partial peer.
    ///
    /// # Errors
    ///
    /// Returns a server boot error when the configured closed role set cannot
    /// be constructed, fenced, reconciled, activated, and published.
    async fn build(self) -> Result<Option<Arc<Oracle>>, ServerBootError> {
        if !crate::config::BifrostRoles::for_target(self.target)
            .contains(&BifrostRuntimeRole::Oracle)
        {
            return Ok(None);
        }
        // A peer-mode Oracle stays reserved but unready until its private
        // listener serves; the serving owner activates it then.
        let activate = self.peer_tls.is_none();
        let built = self.construct().await?;
        built
            .start_reconcile_activate_publish(activate)
            .await
            .map(Some)
    }

    /// Constructs one Oracle role and retains its reserved fence.
    ///
    /// # Errors
    /// Returns [`ServerBootError::OraclePeer`] when security, dependency, or
    /// durable-role construction fails.
    async fn construct(self) -> Result<BuiltOracleRole, ServerBootError> {
        let Self {
            postgres,
            catalog,
            resources: roles,
            config,
            target: _,
            deployment_profile,
            cluster,
            node_id,
            advertise_addr,
            peer_tls,
            local_scribe,
            audit,
            shutdown,
        } = self;
        // The same immutable identity serves Scribe-tail discovery and the
        // Analytical east-west plane; naming it twice would let the two drift.
        let tail_tls = peer_tls.clone();
        let security_audit = Arc::new(
            PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&audit))
                .await
                .map_err(|error| ServerBootError::OraclePeer(error.to_string()))?,
        );
        let authority = Arc::new(OraclePeerAuthority::new(security_audit.clone()));
        let resource_plan = roles.plan();
        let resources = roles.oracle().ok_or_else(|| {
            ServerBootError::OraclePeer(
                "Oracle role selected without a composed Oracle capability".to_owned(),
            )
        })?;
        let configured_cpu = resource_plan.effective_cpu as f64;
        let memory_bytes_per_slot = u64::try_from(
            bifrost_oracle::resources::ORACLE_PARTITION_MEMORY_BYTES,
        )
        .map_err(|_| ServerBootError::OraclePeer("worker quantum exceeds u64".to_owned()))?;
        // Derive Oracle capability sizing from the portable resource plan.
        let memory_budget_bytes = u64::try_from(resource_plan.managed_memory_bytes)
            .map_err(|_| ServerBootError::OraclePeer("memory budget exceeds u64".to_owned()))?;
        let raw_slots = u32::try_from(
            bifrost_oracle::resources::oracle_worker_slots(resource_plan)
                .map_err(|error| ServerBootError::OraclePeer(error.to_string()))?,
        )
        .map_err(|_| ServerBootError::OraclePeer("Oracle slot count exceeds u32".to_owned()))?;
        let calibrated =
            crate::config::load_oracle_admission_translation(&config.oracle, raw_slots)
                .map_err(ServerBootError::OraclePeer)?;
        // Without an approved calibration profile the split is derived from the
        // same raw units the capability advertises, so a pod's local capacity is
        // never a number an operator has to reconcile by hand.
        let default_split = OracleClassSplit::derive(raw_slots);
        let oracle_config = OracleConfig {
            max_workers_per_query: config.oracle.max_workers_per_query,
            file_scan_bytes_per_task: config.oracle.file_scan_bytes_per_task,
            attempt_memory_bytes: config.oracle.max_frame_bytes.min(8 * 1024 * 1024),
            interactive_slots: calibrated
                .as_ref()
                .map_or(default_split.interactive_floor_units, |value| {
                    value.interactive_slots
                }),
            analytical_slots: calibrated
                .as_ref()
                .map_or(default_split.analytical_max_units, |value| {
                    value.analytical_slots
                }),
            tenant_interactive_slots: calibrated
                .as_ref()
                .map_or(default_split.total_units(), |value| {
                    value.tenant_interactive_slots
                }),
            tenant_analytical_slots: calibrated
                .as_ref()
                .map_or(default_split.analytical_max_units, |value| {
                    value.tenant_analytical_slots
                }),
            queue_capacity: calibrated.as_ref().map_or(
                u32::try_from(config.oracle.admission_waiters).map_err(|_| {
                    ServerBootError::OraclePeer("Oracle queue capacity exceeds u32".to_owned())
                })?,
                |value| value.queue_capacity,
            ),
            max_queue_wait: calibrated.as_ref().map_or(
                Duration::from_millis(config.oracle.max_queue_wait_ms),
                |value| value.max_queue_wait,
            ),
            default_deadline: config.oracle.default_query_deadline(),
            max_deadline: config.oracle.max_query_deadline(),
            ..OracleConfig::default()
        };
        let capabilities = OracleCapabilitiesV1 {
            storage_protocol_version: 1,
            cpu_cores: configured_cpu,
            memory_budget_bytes,
            cpu_cores_per_slot: 1.0,
            memory_bytes_per_slot,
            raw_slots,
            usable_slots: raw_slots,
            supported_classes: oracle_supported_classes(oracle_config.analytical_slots),
            max_workers_per_query: u32::try_from(config.oracle.max_workers_per_query)
                .map_err(|_| ServerBootError::OraclePeer("worker fanout exceeds u32".to_owned()))?,
        };
        // Publish the resolved split on the shared process root before any
        // query or follower can charge it, so leader admission and follower
        // acquisition enforce one local capacity rather than two derivations.
        let split = resources.install_class_split(OracleClassSplit {
            interactive_floor_units: oracle_config.interactive_slots,
            analytical_max_units: oracle_config.analytical_slots,
        });
        let running_slots = usize::try_from(split.total_units()).map_err(|_| {
            ServerBootError::OraclePeer("Oracle slot count exceeds usize".to_owned())
        })?;
        // Query concurrency is the single number that decides whether this node
        // serves or queues, and it is derived rather than configured. An
        // operator diagnosing query latency needs it at startup, not inferred
        // from a saturation warning under load.
        tracing::info!(
            running_slots,
            interactive_floor_units = split.interactive_floor_units,
            analytical_max_units = split.analytical_max_units,
            configured = resource_plan.oracle_query_slot_limit.is_some(),
            admission_waiters = config.oracle.admission_waiters,
            effective_cpu = resource_plan.effective_cpu,
            managed_memory_bytes = resource_plan.managed_memory_bytes,
            "Oracle admission capacity resolved"
        );
        let reservations = Arc::new(ReservationRegistry::new(running_slots, 1_024));
        let snapshot = cluster.snapshot();
        validate_remote_oracle_addresses(
            deployment_profile,
            snapshot
                .live_oracles()
                .into_iter()
                .filter(|lease| lease.key.node_id != node_id)
                .map(|lease| lease.address.as_str()),
        )?;
        // Remote Oracle peers exist only in peer mode, which always carries
        // the cluster mTLS identity; the local `all` target dispatches in-process.
        let remote_transport = tail_tls.clone().map(|tls| {
            Arc::new(TonicOraclePeerTransport::with_tls(
                Arc::clone(&cluster),
                tls,
            ))
        });
        let lifecycle_transport = Arc::new(crate::oracle::OracleLifecycleTransport::new(
            Arc::clone(&cluster),
            node_id,
            tail_tls.clone(),
        ));
        let tail_discovery = Arc::new(crate::oracle::RegistryTailStreamDiscovery::new(
            tail_tls,
            local_scribe.as_ref().map(|scribe| scribe.tail_service()),
        ));
        let stage_authority: Arc<dyn bifrost_oracle::oracle::peer::OracleStageAuthority> =
            authority.clone();
        let role = cluster
            .reserve_oracle(advertise_addr, capabilities)
            .await
            .map_err(|error| ServerBootError::OraclePeer(error.to_string()))?;
        let oracle_resources = roles.oracle().ok_or_else(|| {
            ServerBootError::OraclePeer(
                "Oracle peer role requires root resource capability".to_owned(),
            )
        })?;
        let worker = Arc::new(OraclePeerWorker::new(
            Arc::clone(&reservations),
            oracle_resources.clone(),
        ));
        let peer = Arc::new(crate::oracle::OraclePeerRuntime::new(
            Arc::clone(&worker),
            Arc::clone(&security_audit),
            lifecycle_transport,
            Arc::clone(&authority),
        ));
        let peer_transports = Arc::new(OraclePeerTransportDirectory::new(
            node_id,
            remote_transport,
            local_scribe.map(|scribe| {
                Arc::new(crate::oracle::ScribeFragmentExecutor::new(scribe))
                    as Arc<dyn bifrost_oracle::oracle::dispatcher::OraclePeerTransport>
            }),
        ));
        let oracle = match OracleEngine::new(OracleBuildConfig {
            shutdown: shutdown.clone(),
            catalog: Arc::clone(&catalog),
            vala: postgres.vala().clone(),
            cluster: Arc::clone(&cluster),
            local_role: role.clone(),
            memory: OracleMemoryResources { resources },
            profiles: crate::query::service::query_profile_recorder(Arc::clone(&audit)),
            audit,
            reservations,
            stage_authority: Some(stage_authority),
            peer_tls,
            tail_discovery: Some(tail_discovery),
            peer_transports: Some(peer_transports),
            config: oracle_config,
        }) {
            Ok(oracle) => Arc::new(oracle),
            Err(error) => {
                release_failed_oracle_role(&cluster, &role, "construction").await;
                return Err(ServerBootError::OraclePeer(error.to_string()));
            }
        };
        Ok(BuiltOracleRole {
            catalog,
            oracle,
            role,
            peer,
            cluster,
            resources: oracle_resources,
            shutdown,
        })
    }
}

/// Rejects plaintext live remote Oracle membership before runtime publication.
///
/// # Errors
/// Returns [`ServerBootError::OraclePeer`] when production membership contains
/// any remote address without the `https://` scheme.
fn validate_remote_oracle_addresses<'a>(
    profile: crate::config::DeploymentProfile,
    addresses: impl Iterator<Item = &'a str>,
) -> Result<(), ServerBootError> {
    if profile.is_production()
        && let Some(address) = addresses
            .into_iter()
            .find(|address| !address.starts_with("https://"))
    {
        return Err(ServerBootError::OraclePeer(format!(
            "live remote Oracle membership address must use https://: {address}"
        )));
    }
    Ok(())
}

/// Fully constructed Oracle role waiting for lifecycle publication.
struct BuiltOracleRole {
    /// Shared catalog retained by the selected Oracle owner.
    catalog: Arc<BifrostCatalog>,
    /// Oracle engine awaiting startup reconciliation.
    oracle: Arc<OracleEngine>,
    /// Reserved cluster role fence.
    role: RegisteredRole,
    /// Oracle-owned private peer service attached after role activation.
    peer: Arc<crate::oracle::OraclePeerRuntime>,
    /// Cluster owner used for activation and snapshot publication.
    cluster: Arc<ClusterRegistry>,
    /// Root-derived Oracle resource capability.
    resources: bifrost_oracle::resources::OracleResources,
    /// One process-wide shutdown token retained through lifecycle publication.
    shutdown: CancellationToken,
}

impl BuiltOracleRole {
    /// Starts reconciliation, optionally activates the role, and publishes query access.
    ///
    /// With `activate` false the fence stays reserved but unready, so no peer
    /// routes to this Oracle before its private listener serves; the serving
    /// owner then calls [`Oracle::activate`]. One-process deployments with no
    /// private listener activate here.
    ///
    /// # Errors
    /// Returns [`ServerBootError::OraclePeer`] when startup reconciliation,
    /// activation, snapshot refresh, or readiness publication fails.
    async fn start_reconcile_activate_publish(
        self,
        activate: bool,
    ) -> Result<Arc<Oracle>, ServerBootError> {
        let Self {
            catalog,
            oracle,
            role,
            peer,
            cluster,
            resources,
            shutdown,
        } = self;
        match tokio::time::timeout(ORACLE_STARTUP_TIMEOUT, oracle.await_startup()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "startup reconciliation").await;
                return Err(ServerBootError::OraclePeer(error.to_string()));
            }
            Err(_) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "startup reconciliation").await;
                return Err(ServerBootError::OraclePeer(
                    "Oracle startup admission reconciliation timed out".to_owned(),
                ));
            }
        }
        if activate {
            if let Err(error) = cluster.activate(&role).await {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "activation").await;
                return Err(ServerBootError::OraclePeer(error.to_string()));
            }
            if let Err(error) = cluster.refresh_snapshot().await {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "snapshot refresh").await;
                return Err(ServerBootError::OraclePeer(error.to_string()));
            }
            oracle.refresh_membership(&cluster.snapshot());
            if !oracle.is_ready() {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "readiness publication").await;
                return Err(ServerBootError::OraclePeer(
                    "Oracle role did not become ready after activation".to_owned(),
                ));
            }
        }
        let lifecycle_transport = peer.lifecycle_transport();
        let query_runtime = match Oracle::new(crate::state::OracleBuildInputs {
            engine: Arc::clone(&oracle),
            catalog,
            registered_role: role.clone(),
            cluster: Arc::clone(&cluster),
            lifecycle_transport,
            resources,
            peer,
            process_drain: shutdown,
            activated: activate,
        }) {
            Ok(runtime) => Arc::new(runtime),
            Err(error) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "lifecycle construction").await;
                return Err(ServerBootError::OraclePeer(error.to_string()));
            }
        };
        Ok(query_runtime)
    }
}

/// Releases a reserved or active Oracle fence after partial boot failure.
async fn release_failed_oracle_role(
    cluster: &ClusterRegistry,
    role: &RegisteredRole,
    phase: &'static str,
) {
    if let Err(error) = cluster.shutdown_role(role.clone()).await {
        tracing::warn!(%error, phase, "failed to release Oracle fence after boot failure");
    }
}

/// Seed `[[trusted_issuers]]` and `[[workload_bindings]]` into Postgres under
/// the implicit tenant. Issuers are seeded first because workload bindings
/// reference them by FK.
///
/// Does nothing when neither list is configured.
///
/// # Errors
/// Returns [`ServerBootError::TenantSlugUnresolved`] when federation entries are
/// configured but `auth.tenant_slug` is unset or does not resolve to an active
/// tenant; [`ServerBootError::InvalidWorkloadBinding`] when a binding's issuer is
/// not a valid https issuer or names no active Service account; and any error
/// [`crate::boot::issuer::seed_trusted_issuers`] returns (human issuer, issuer
/// discovery, sealing, or [`ServerBootError::Sql`] write failures).
async fn seed_federation(
    postgres: &ServerPostgres,
    config: &WyrdServerConfig,
    kms: Option<&WyrdKms>,
) -> Result<(), ServerBootError> {
    // Seed `[[trusted_issuers]]` and `[[workload_bindings]]` into Postgres under
    // the implicit tenant. Both resolve the slug through the same
    // `WyrdPostgres::resolve_tenant_slug` the request handlers use, so the bound
    // tenant matches request-time lookups by construction. Each binding names
    // its stable Service account, never one derived from token claims.
    if !config.trusted_issuers.is_empty() || !config.workload_bindings.is_empty() {
        let slug = config.auth.tenant_slug.as_ref().ok_or_else(|| {
            ServerBootError::TenantSlugUnresolved {
                slug: "(unset)".to_owned(),
            }
        })?;
        let tenant_id = crate::boot::issuer::resolve_implicit_tenant(postgres.wyrd(), slug).await?;

        crate::boot::issuer::seed_trusted_issuers(
            postgres.wyrd(),
            tenant_id,
            &config.trusted_issuers,
            kms,
        )
        .await?;

        let bindings = build_workload_bindings(&config.workload_bindings, tenant_id)?;
        crate::boot::issuer::seed_workload_bindings(postgres.wyrd(), tenant_id, &bindings).await?;
    }
    Ok(())
}

/// Declare every `[[mcp.registrations]]` Card for its tenant.
///
/// Each file goes through the ordinary registry declaration, attributed to the
/// tenant's SYSTEM principal because the operator's configuration, not a
/// caller, asked for it. A startup registration is therefore the same Card a
/// runtime declaration makes: an identical document already registered is a
/// no-op, changed content at that identity is refused, and a new version is declared.
/// There is no separate startup catalog.
///
/// # Errors
/// Returns [`ServerBootError::TenantSlugUnresolved`] when a `tenant_key` names
/// no active tenant, [`ServerBootError::Sql`] when the tenant cannot be read,
/// and [`ServerBootError::McpRegistration`] when a file is not exactly one
/// `Mcp` Card, the tenant has no SYSTEM principal, or the registry refuses the
/// declaration.
async fn register_mcp_cards(
    state: &AppState,
    config: &WyrdServerConfig,
) -> Result<(), ServerBootError> {
    for registration in &config.mcp.registrations {
        let refused = |reason: String| ServerBootError::McpRegistration {
            card: registration.card.clone(),
            reason,
        };
        let tenant = crate::boot::issuer::resolve_implicit_tenant(
            state.postgres.wyrd(),
            &registration.tenant_key,
        )
        .await?;
        let request = wyrd_loader::load(&registration.card)
            .and_then(wyrd_loader::build_declaration_input)
            .map_err(|error| refused(error.to_string()))?
            .to_declare_card_request();
        if !matches!(request.submissions.as_slice(), [card] if card.kind == wyrd_spec::envelope::CardKind::Mcp)
        {
            return Err(refused(
                "the file must hold exactly one Mcp Card".to_owned(),
            ));
        }
        let mut conn = state.postgres.tenant_conn(tenant).await?;
        let system = wyrd_sql::queries::auth::service_accounts::system_principal_id(&mut conn)
            .await
            .map_err(|error| refused(error.to_string()))?
            .ok_or_else(|| refused("the tenant has no active SYSTEM principal".to_owned()))?;
        conn.commit()
            .await
            .map_err(|error| refused(error.to_string()))?;
        let caller = crate::components::auth::Caller {
            data_tenant_id: tenant,
            principal: wyrd_runtime::Principal::new(
                wyrd_spec::auth::PrincipalId::new(system),
                wyrd_runtime::PrincipalKind::System,
                tenant,
                wyrd_runtime::permission::PermissionSet::from_iter([wyrd_runtime::Permission {
                    resource: wyrd_runtime::permission::Resource::Cards,
                    action: wyrd_runtime::permission::Action::Write,
                    scope: wyrd_runtime::permission::PermissionScope::All,
                }]),
            ),
            request_id: wyrd_spec::request_id::RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        };
        // A fresh key per boot: the registry's content rules, not replay of
        // an earlier boot, decide whether this document is new, identical, or
        // in conflict.
        let key = format!("mcp-registration-{}", uuid::Uuid::now_v7());
        let declared =
            crate::components::cards::service::declare_card(state, &caller, &key, request)
                .await
                .map_err(|error| refused(error.to_string()))?;
        tracing::info!(card = %declared.root.name, version = %declared.root.version, "external MCP registered from configuration");
    }
    Ok(())
}

/// Build the deployment stored-secret facade from `[kms]`.
///
/// Returns `Ok(None)` when no `[kms]` setting is present; secret-free
/// deployments need none, and boot proves none are stored. Any setting
/// selects a facade, which must then be valid for the deployment profile.
///
/// # Errors
/// Returns [`ServerBootError::Kms`] naming the offending setting (never a
/// key or token) when the configuration is invalid, `memory` in production,
/// or an endpoint is not https in production.
pub fn build_kms(config: &WyrdServerConfig) -> Result<Option<Arc<WyrdKms>>, ServerBootError> {
    if config.kms.is_unset() {
        return Ok(None);
    }
    let kms = WyrdKms::new(&config.kms, config.deployment_profile.is_production())
        .map_err(|error| ServerBootError::Kms(error.to_string()))?;
    tracing::info!(backend = ?kms.backend(), "stored-secret encryption configured");
    Ok(Some(Arc::new(kms)))
}

/// Map `[[workload_bindings]]` config entries to domain [`WorkloadBinding`]s, all
/// bound to the resolved implicit `tenant_id` (F4).
///
/// # Errors
/// Returns [`ServerBootError::InvalidWorkloadBinding`] when an entry's issuer URL
/// is not a valid https issuer.
pub fn build_workload_bindings(
    entries: &[WorkloadBindingEntry],
    tenant_id: DataTenantId,
) -> Result<Vec<WorkloadBinding>, ServerBootError> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| build_workload_binding(index, entry, tenant_id))
        .collect()
}

/// Build a single [`WorkloadBinding`] from a config entry under `tenant_id`.
///
/// `index` is the entry's position in `[[workload_bindings]]` and is reported
/// in the error so operators can find the bad entry.
///
/// # Errors
/// Returns [`ServerBootError::InvalidWorkloadBinding`] when the entry's issuer
/// is not a valid https issuer URL.
fn build_workload_binding(
    index: usize,
    entry: &WorkloadBindingEntry,
    tenant_id: DataTenantId,
) -> Result<WorkloadBinding, ServerBootError> {
    let issuer = IssuerUrl::new(entry.issuer.clone()).map_err(|error| {
        ServerBootError::InvalidWorkloadBinding {
            index,
            message: format!("issuer URL is not a valid https issuer: {error}"),
        }
    })?;
    Ok(WorkloadBinding {
        tenant_id,
        issuer,
        subject: entry.subject.clone(),
        audience: entry.audience.clone(),
        principal_id: entry.principal_id,
        workload_uid: entry.workload_uid.clone(),
    })
}

/// Spawn the storage sweeper if enabled and the operator pool is available.
///
/// Returns `None` when the sweeper is disabled or the operator pool is absent.
///
/// # Errors
/// Returns [`wyrd_storage::StorageError`] when the sweeper config cannot be read
/// from the process environment.
pub fn spawn_storage_sweeper(
    state: &AppState,
    shutdown: CancellationToken,
) -> Result<Option<tokio::task::JoinHandle<()>>, wyrd_storage::StorageError> {
    let cfg = wyrd_storage::sweeper::SweeperConfig::from_env()?;
    if !cfg.enabled {
        tracing::info!("storage sweeper disabled via WYRD_STORAGE_SWEEPER_ENABLED=false");
        return Ok(None);
    }

    let Some(operator_pool) = state.postgres.operator_pool() else {
        tracing::warn!("storage sweeper skipped because operator pool is unavailable");
        return Ok(None);
    };

    let sweeper = wyrd_storage::sweeper::Sweeper::new(
        Arc::clone(&state.storage),
        operator_pool,
        state.postgres.wyrd().clone(),
        cfg,
        shutdown,
    );
    Ok(Some(tokio::spawn(async move { sweeper.run().await })))
}

/// Build the single supervised Redux Forge maintenance scheduler future.
///
/// The returned future is the actual scheduler loop. The server inserts it
/// directly into its supervised `JoinSet`, so an unexpected completion or
/// panic cannot be hidden behind a detached shutdown waiter.
///
/// # Errors
/// Returns [`ServerBootError::ForgeSchedulerRequired`] when the real server
/// state was not assembled with a Forge owner.
pub fn spawn_maintenance_scheduler(
    state: &AppState,
    shutdown: CancellationToken,
) -> Result<
    Option<impl Future<Output = Result<(), ForgeError>> + Send + 'static + use<>>,
    ServerBootError,
> {
    let Some(forge) = state.forge_handle().cloned() else {
        return Ok(None);
    };
    let readiness = state
        .bifrost
        .forge()
        .map(Forge::coordinator_readiness)
        .unwrap_or_default();
    Ok(Some(async move { forge.run(shutdown, readiness).await }))
}

/// Loads the outbound cluster mTLS identity when peer mode is enabled.
///
/// The default in-process deployment returns `None` and reads nothing. Peer
/// mode fails closed here: an unreadable bundle is a boot failure rather than
/// a transport that refuses every call later.
///
/// # Errors
///
/// Returns [`ServerBootError::OraclePeer`] when the peer TLS bundle cannot be read.
fn build_bifrost_peer_tls(
    peer: &crate::config::BifrostPeerConfig,
) -> Result<Option<BifrostPeerTls>, ServerBootError> {
    Ok(peer
        .read_bundle()
        .map_err(ServerBootError::OraclePeer)?
        .map(|bundle| {
            BifrostPeerTls::new(
                bundle.ca_certificate,
                crate::config::PEER_SERVER_NAME.to_owned(),
                bundle.certificate_chain,
                bundle.private_key,
            )
        }))
}

/// Ensure production Card recovery can run through the Wyrd operator pool.
pub fn check_card_recovery_pool(state: &AppState) -> Result<(), ServerBootError> {
    check_card_recovery_pool_inner(
        state.postgres.operator_pool().is_some(),
        state.settings.deployment_profile,
    )
}

fn check_card_recovery_pool_inner(
    has_operator_pool: bool,
    profile: crate::config::DeploymentProfile,
) -> Result<(), ServerBootError> {
    if !has_operator_pool {
        if profile.is_production() {
            return Err(ServerBootError::CardRecoveryPoolRequired);
        }
        tracing::warn!(
            "Wyrd operator pool is not configured — Card recovery is disabled (dev/test only)"
        );
    }
    Ok(())
}

/// Returns the query classes this pod's own local split can actually admit.
///
/// Interactive is always served. Analytical is advertised only when the local
/// split reserves at least one Analytical slot, because a leader that
/// deterministically selects a replica advertising a class it always refuses
/// would fail a query a capable replica could have served.
fn oracle_supported_classes(analytical_slots: u32) -> Vec<QueryClass> {
    if analytical_slots > 0 {
        vec![QueryClass::Interactive, QueryClass::Analytical]
    } else {
        vec![QueryClass::Interactive]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A pod advertises Analytical only when its own split can admit one.
    ///
    /// # Panics
    ///
    /// Panics when a disabled split still advertises the class.
    #[test]
    fn oracle_advertises_only_locally_admissible_classes() {
        assert_eq!(
            oracle_supported_classes(0),
            vec![QueryClass::Interactive],
            "a split that disables Analytical must not advertise it"
        );
        assert_eq!(
            oracle_supported_classes(1),
            vec![QueryClass::Interactive, QueryClass::Analytical]
        );
    }

    /// The compaction runtime is role-scoped and sized from effective CPU.
    ///
    /// Only a process that actually runs admitted plans builds a dedicated
    /// executor, and its admission bounds follow the resolved effective CPU
    /// rather than a second knob that could disagree. Memory is not bounded
    /// here: every rewrite charges the one shared governor.
    ///
    /// # Panics
    ///
    /// Panics when a non-worker role builds an executor or the derived
    /// admission bounds do not follow effective CPU.
    #[test]
    fn forge_runtime_is_role_scoped_and_cpu_sized() {
        let mut plan = ResourcePlan {
            memory_limit_bytes: 4 * 1024 * 1024 * 1024,
            effective_cpu: 6,
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes:
                bifrost_oracle::resources::partitioning::ORACLE_PARTITION_SCAN_BYTES,
            server_memory_min_bytes: 1024 * 1024 * 1024,
            managed_memory_bytes: 3 * 1024 * 1024 * 1024,
            scribe_enabled: false,
            oracle_enabled: false,
            forge_enabled: true,
            scratch_limit_bytes: 1024 * 1024 * 1024,
            scribe_workers: bifrost_oracle::resources::ScribeWorkers::resolve(
                6,
                bifrost_oracle::resources::ScribeWorkerOverrides::default(),
            ),
        };
        let forge_runtime = ForgeRuntimeConfig::default();
        let worker = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(
            worker.max_task_parallelism, 6,
            "one parallelism unit per effective CPU"
        );
        assert_eq!(
            worker.pending_task_parallelism, 96,
            "pending queue holds (effective_cpu * 16).max(64)"
        );
        assert_eq!(worker.per_tenant_active_cap, 1);
        worker
            .validate()
            .expect("composition-derived bounds are usable");
        assert_eq!(
            ForgeConfig::default_max_plan_parallelism(plan.effective_cpu),
            plan.effective_cpu.clamp(1, 16),
            "per-plan parallelism allocates effective CPU clamped to 1..=16"
        );
        assert_eq!(ForgeConfig::default_max_plan_parallelism(1), 1);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(2), 2);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(4), 4);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(16), 16);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(64), 16);
        plan.effective_cpu = 16;
        let worker_16 = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(worker_16.max_task_parallelism, 16);
        assert_eq!(worker_16.pending_task_parallelism, 256);
        plan.effective_cpu = 0;
        assert_eq!(
            ForgeConfig::default_max_plan_parallelism(plan.effective_cpu),
            1,
            "per-plan parallelism never falls below one"
        );
        let worker_zero = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(worker_zero.max_task_parallelism, 1);
        assert_eq!(worker_zero.pending_task_parallelism, 64);
        worker_zero
            .validate()
            .expect("running parallelism never falls below one");

        // Only the Forge worker role reaches the executor construction at all.
        let production = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("boot module has production source before tests");
        assert_eq!(
            production
                .matches("compaction_runtime = ForgeCompactionRuntime::new(Some(runtime))")
                .count(),
            1,
            "exactly one composition site installs the dedicated executor"
        );
        let installed = production
            .split("compaction_runtime = ForgeCompactionRuntime::new(Some(runtime))")
            .next()
            .expect("source before the install site");
        assert!(
            installed
                .rsplit("if roles.contains(")
                .next()
                .is_some_and(|guard| guard.starts_with("&BifrostRuntimeRole::ForgeWorker)")),
            "the executor must be built only under the Forge worker role guard"
        );
    }

    /// Boot rejects an expanded request above the cap while accepting its exact boundary.
    ///
    /// # Panics
    ///
    /// Panics if a cap one byte too small is accepted or the exact cap is refused.
    #[test]
    fn scribe_boot_rejects_expanded_request_above_cap() {
        let config = crate::config::ScribeRuntimeConfig::default();
        let required = config.ingest_limits().expanded_bytes();
        let error = validate_scribe_expanded_request(config, required - 1)
            .expect_err("an expanded request above the cap must fail boot");
        assert!(error.to_string().contains("configured expanded request"));
        validate_scribe_expanded_request(config, required)
            .expect("an expanded request equal to the cap must remain bootable");
    }

    /// An empty `forge` config resolves to the compiled `ForgeConfig` default
    /// and the default maintenance interval, pinning byte-identical no-config
    /// behavior (AC1).
    ///
    /// # Panics
    ///
    /// Panics when the resolved config or interval differs from the compiled
    /// defaults, including the 2 GiB deployment file target.
    #[test]
    fn resolve_forge_config_defaults_match_compiled_defaults() {
        let (config, maintenance_interval) = resolve_forge_config(&ForgeRuntimeConfig::default());
        assert_eq!(config, ForgeConfig::default());
        assert_eq!(
            config.default_target_file_size_bytes,
            2 * 1024 * 1024 * 1024,
            "an unset deployment file target is 2 GiB, not Iceberg's 512 MiB"
        );
        assert_eq!(maintenance_interval, DEFAULT_MAINTENANCE_INTERVAL);
    }

    /// Supplied `forge` values override the compiled defaults on exactly the
    /// promoted fields, and the resolved config still validates fail-closed.
    ///
    /// # Panics
    ///
    /// Panics when a supplied value is not carried into the resolved config or
    /// when the overridden config fails validation.
    #[test]
    fn resolve_forge_config_applies_supplied_overrides() {
        let runtime = ForgeRuntimeConfig {
            orphan_gc_ttl_secs: Some(3_600),
            snapshot_retention_secs: Some(43_200),
            orphan_gc_max_list_pages: Some(64),
            orphan_gc_run_budget_secs: Some(30),
            maintenance_interval_secs: Some(45),
            target_file_size_bytes: Some(4_294_967_296),
            ..ForgeRuntimeConfig::default()
        };
        let (config, maintenance_interval) = resolve_forge_config(&runtime);
        assert_eq!(config.default_target_file_size_bytes, 4_294_967_296);
        assert_eq!(config.orphan_gc_ttl, Duration::from_hours(1));
        assert_eq!(config.snapshot_retention, Duration::from_hours(12));
        assert_eq!(config.orphan_gc_max_list_pages, 64);
        assert_eq!(config.orphan_gc_run_budget, Duration::from_secs(30));
        assert_eq!(maintenance_interval, Duration::from_secs(45));
        config
            .validate()
            .expect("resolved override config must validate");
        // Fields outside the promoted set retain their compiled defaults.
        assert_eq!(config.lease_ttl, ForgeConfig::default().lease_ttl);
    }

    /// A zeroed promoted duration resolves through and is rejected by the
    /// downstream `ForgeConfig::validate` fail-closed check.
    ///
    /// # Panics
    /// Panics if `validate` accepts the zero orphan-GC TTL.
    #[test]
    fn resolve_forge_config_zero_value_is_rejected_by_validate() {
        let runtime = ForgeRuntimeConfig {
            orphan_gc_ttl_secs: Some(0),
            ..ForgeRuntimeConfig::default()
        };
        let (config, _) = resolve_forge_config(&runtime);
        assert!(config.validate().is_err());
    }

    /// Production boot rejects a plaintext address discovered from live membership.
    #[test]
    fn production_boot_rejects_http_live_remote_oracle_member() {
        let addresses = HashMap::from([(
            NodeId::new(uuid::Uuid::now_v7()),
            "http://oracle-remote.internal:50052".to_owned(),
        )]);
        let error = validate_remote_oracle_addresses(
            crate::config::DeploymentProfile::Production,
            addresses.values().map(String::as_str),
        )
        .expect_err("plaintext live membership must fail before publication");
        assert!(error.to_string().contains("must use https://"));
    }

    fn implicit_tenant() -> DataTenantId {
        "01890f28-7c4a-7000-98e7-4f4a3c2d1b01"
            .parse()
            .expect("static tenant id is valid")
    }

    /// Valid `[[workload_bindings]]` entry with an https issuer, subject,
    /// audience, and principal id, for binding-construction tests.
    ///
    /// # Panics
    /// Panics when the static principal id does not parse.
    fn sample_binding_entry() -> WorkloadBindingEntry {
        WorkloadBindingEntry {
            issuer: "https://idp.example.com".to_owned(),
            subject: "system:serviceaccount:default/my-sa".to_owned(),
            audience: Some("my-audience".to_owned()),
            principal_id: "01890f28-7c4a-7000-98e7-4f4a3c2d1b02"
                .parse()
                .expect("static principal id is valid"),
            workload_uid: None,
        }
    }

    #[test]
    fn workload_binding_binds_resolved_implicit_tenant() {
        let tenant = implicit_tenant();
        let bindings =
            build_workload_bindings(&[sample_binding_entry()], tenant).expect("bindings build");

        assert_eq!(bindings.len(), 1);
        // F4: every binding carries the resolved implicit tenant, never a sentinel.
        assert_eq!(bindings[0].tenant_id, tenant);
        assert_ne!(bindings[0].tenant_id, DataTenantId::SYSTEM_OWNER);
    }

    /// Boot refuses a workload binding whose issuer uses plain `http://`.
    ///
    /// # Panics
    /// Panics when the non-https binding builds or fails with an error other than
    /// [`ServerBootError::InvalidWorkloadBinding`].
    #[test]
    fn workload_binding_rejects_a_non_https_issuer() {
        let tenant = implicit_tenant();
        let mut entry = sample_binding_entry();
        entry.issuer = "http://idp.example.com".to_owned();

        let error = build_workload_bindings(&[entry], tenant)
            .expect_err("a non-https issuer binding must be rejected at boot");

        assert!(
            matches!(error, ServerBootError::InvalidWorkloadBinding { .. }),
            "expected InvalidWorkloadBinding, got {error:?}"
        );
    }
}

#[cfg(test)]
/// Postgres-backed boot fixtures and regressions shared by crate tests.
pub(crate) mod pg_tests {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use std::sync::Arc;
    use tempfile::tempdir;

    /// Production and test serving paths publish the same one-composite ownership shape.
    ///
    /// # Panics
    /// Panics when the shared boot helper duplicates Gate, catalog, peer, or tail owners.
    #[test]
    fn production_and_test_server_share_bifrost_composition() {
        use crate::config::{BifrostRoles, BifrostRuntimeRole as Role, ServerTarget};

        let cases = [
            (ServerTarget::Direct, vec![Role::Scribe, Role::Oracle]),
            (ServerTarget::Worker, vec![Role::Scribe, Role::Oracle]),
            (ServerTarget::BifrostQuery, vec![Role::Oracle]),
            (ServerTarget::BifrostIngest, vec![Role::Scribe]),
            (
                ServerTarget::BifrostMaintenance,
                vec![Role::ForgeCoordinator, Role::ForgeWorker],
            ),
            (
                ServerTarget::Combined,
                vec![
                    Role::Scribe,
                    Role::ForgeCoordinator,
                    Role::ForgeWorker,
                    Role::Oracle,
                ],
            ),
        ];

        for (target, expected) in cases {
            let selected = BifrostRoles::for_target(target);
            assert_eq!(selected.iter().copied().collect::<Vec<_>>(), expected);
            assert_eq!(selected.serves_gate(), selected.serves_api());
        }
    }

    use wyrd_storage::{LocalSigner, StorageHandle};

    use crate::postgres::ServerPostgres;

    #[tokio::test(flavor = "current_thread")]
    async fn app_state_retains_only_runtime_pools() {
        let app_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        let admin_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        let wyrd = wyrd_sql::WyrdPostgres::from_pools(app_pool.clone(), Some(admin_pool));
        let vala = vala_sql::ValaPostgres::from_pool(app_pool);
        let postgres = Arc::new(ServerPostgres::from_parts(wyrd, vala));
        let root = tempdir().expect("temp dir");
        let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
        let storage = Arc::new(StorageHandle::new(signer));
        let state = crate::test_support::test_app_state(
            postgres,
            storage,
            crate::test_support::test_catalog().await,
        );

        assert!(state.postgres.operator_pool().is_some());
        assert_eq!(
            state.storage.backend(),
            wyrd_spec::storage::StorageBackendKind::Local
        );
    }
}

#[cfg(test)]
mod kms_boot_pg_tests {
    use wyrd_dev_fixtures::pg::{PgFixture, seed_active_human_connection};

    use super::*;

    /// A deployment without `[kms]` boots while no secret is stored, and
    /// refuses to boot with `Kms` once any store holds one, Operator
    /// connections and human connections alike, since it could never open
    /// that envelope.
    ///
    /// # Panics
    /// Panics when the fixture cannot be seeded or a boot outcome differs.
    #[tokio::test]
    async fn keyless_boot_refuses_only_when_ciphertext_is_stored() {
        use wyrd_spec::ids::{ConnectionName, OperatorConnectionId};
        use wyrd_spec::operator_connection::OperatorConnectionConfig;
        use wyrd_sql::queries::operator_connections::{
            NewConnection, SealedSecret, insert_connection,
        };

        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool().clone();
        refuse_unopenable_secrets(Some(operator.clone()), None)
            .await
            .expect("a keyless deployment with no stored secret boots");

        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        insert_connection(
            &mut conn,
            &NewConnection {
                connection_id: OperatorConnectionId::new_v7(),
                name: &ConnectionName::new("ops").expect("connection name"),
                config: &OperatorConnectionConfig::Slack {
                    workspace_id: "T0001".to_owned(),
                },
                sealed: &SealedSecret {
                    envelope: vec![1, 2],
                },
                secret_version: 1,
                attribution: wyrd_spec::auth::Attribution::direct(
                    wyrd_runtime::principal::PrincipalId::new(uuid::Uuid::now_v7()),
                ),
            },
        )
        .await
        .expect("connection inserts")
        .expect("connection name is free");
        conn.commit().await.expect("seed commits");
        let refused = refuse_unopenable_secrets(Some(operator.clone()), None)
            .await
            .expect_err("a keyless deployment with an Operator secret refuses to boot");
        assert!(matches!(refused, ServerBootError::Kms(_)), "{refused:?}");

        let superuser = fixture.superuser_pool().expect("superuser pool opens");
        sqlx::query("DELETE FROM wyrd.operator_connections")
            .execute(&superuser)
            .await
            .expect("the Operator secret is removed");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let binding = seed_active_human_connection(&mut conn)
            .await
            .expect("connection seeds");
        conn.commit().await.expect("seed commits");
        sqlx::query(
            "UPDATE wyrd.auth_human_connections \
             SET client_auth = 'SecretPost', client_secret_enc = '\\x0102'::bytea \
             WHERE connection_id = $1",
        )
        .bind(binding.connection_id)
        .execute(&superuser)
        .await
        .expect("a sealed secret is stored");

        let refused = refuse_unopenable_secrets(Some(operator), None)
            .await
            .expect_err("a keyless deployment with a stored secret refuses to boot");
        assert!(matches!(refused, ServerBootError::Kms(_)), "{refused:?}");
    }
}
