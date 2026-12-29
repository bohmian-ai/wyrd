//! Server boot sequence for SQL-backed Wyrd runtime state.

pub mod auth;
pub mod init;
pub mod issuer;
pub mod node_identity;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wyrd_server_bifrost::config::ForgeRuntimeConfig;

use bifrost_oracle::catalog::BifrostCatalog;
use bifrost_oracle::cluster::{BifrostPeerTls, ClusterRegistry};
use bifrost_oracle::forge::ForgeError;
use bifrost_oracle::resources::{BifrostRole, BifrostRoleResources, BifrostRuntimeResources};
use bifrost_oracle::stream_identity::NodeId;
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
use wyrd_server_bifrost::resolve_forge_config;
use wyrd_server_platform::StoredSecretMaintenance;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::IssuerUrl;
use wyrd_spec::vala::api::NodeId as ClusterNodeId;
use wyrd_sql::OperatorPool;
use wyrd_sql::dsn::{DsnError, ResolvedDsns};
use wyrd_storage::{StorageHandle, settings::from_env as load_storage_settings};

use crate::components::health::Health;
use crate::config::{WorkloadBindingEntry, WyrdServerConfig};
use crate::state::AppState;
use wyrd_auth::pg_resolvers::{PgIssuerResolver, PgWorkloadBindingResolver};
use wyrd_server_auth::OperatorSecrets;
use wyrd_server_auth::ServerAuth;
use wyrd_server_bifrost::config::BifrostRuntimeRole;
use wyrd_server_bifrost::data_root::{BifrostDataRoot, BifrostDataRootError};
use wyrd_server_bifrost::{Forge, ForgeCompactionRuntime, ScribeCoordinationRuntime};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_foundation::{EngineWorker, ProductionValidationError, ServerSettings};
use wyrd_server_gateway::Gateway;
use wyrd_server_github::review_cache::{CodeReviewMetadata, CodeReviewObjects};
use wyrd_server_mcp::Mcp;
use wyrd_server_registry::storage::coverage::StorageProducer;
use wyrd_server_verification::hosted::blocks::HostedBlocks;
use wyrd_server_verification::operators::{OperatorDelivery, ProviderEndpoints};
use wyrd_server_verification::{Verification, VerificationRuntime};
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

/// Errors raised while assembling server state.
#[derive(Debug, thiserror::Error)]
pub enum ServerBootError {
    /// The serving database URLs are missing or invalid.
    #[error(transparent)]
    Postgres(#[from] DsnError),
    /// The GitHub App configuration is invalid.
    #[error(transparent)]
    Github(#[from] wyrd_server_foundation::ConfigError),
    /// Pool construction, schema readiness, or a SQL operation failed.
    #[error(transparent)]
    Sql(#[from] wyrd_sql::error::SqlError),
    /// Deletions a restored database lost could not be put back.
    #[error("workspace deletions could not be reapplied: {0}")]
    Deletions(#[source] Box<wyrd_spec::error::WyrdError>),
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
    BuiltinTables(#[from] Box<wyrd_server_platform::platform::builtins::BuiltinTablesError>),
}

impl From<wyrd_server_bifrost::BifrostBootError> for ServerBootError {
    fn from(error: wyrd_server_bifrost::BifrostBootError) -> Self {
        match error {
            wyrd_server_bifrost::BifrostBootError::DataRoot(err) => Self::BifrostDataRoot(err),
            wyrd_server_bifrost::BifrostBootError::ForgeSchedulerRequired { detail } => {
                Self::ForgeSchedulerRequired { detail }
            }
            wyrd_server_bifrost::BifrostBootError::Forge(err) => Self::Forge(err),
            wyrd_server_bifrost::BifrostBootError::Scribe(msg) => Self::Scribe(msg),
            wyrd_server_bifrost::BifrostBootError::OraclePeer(msg) => Self::OraclePeer(msg),
            wyrd_server_bifrost::BifrostBootError::PeerLocalStorage => Self::PeerLocalStorage,
        }
    }
}

/// Constructs the external dependency graph injected into Bifrost composition.
///
/// # Errors
/// Returns a boot error when Postgres readiness, storage, catalog, resource
/// detection, or volume-root preparation fails.
async fn build_bifrost_external_dependencies(
    dsns: &ResolvedDsns,
    config: &wyrd_server_bifrost::config::BifrostRuntimeConfig,
    forge: &ForgeRuntimeConfig,
    target: wyrd_server_foundation::ServerTarget,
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
    let node_id = if wyrd_server_bifrost::config::BifrostRoles::for_target(target)
        .contains(&BifrostRuntimeRole::Scribe)
    {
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
    let roles = wyrd_server_bifrost::config::BifrostRoles::for_target(target);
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
        outbox_writers = wyrd_server_outbox::scribe_outbox::SCRIBE_WRITERS,
        outbox_lanes = wyrd_server_outbox::scribe_outbox::SCRIBE_LANES,
        outbox_deliveries_per_writer = wyrd_server_outbox::scribe_outbox::FRAMES_IN_FLIGHT,
        outbox_deliveries = wyrd_server_outbox::scribe_outbox::SCRIBE_DELIVERIES,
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

#[cfg(not(any(test, feature = "test-support")))]
use wyrd_server_bifrost::compose_bifrost;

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
    #[cfg(any(test, feature = "test-support"))]
    pub bifrost_test_controls: Option<wyrd_server_bifrost::BifrostTestControls>,
    /// Test-tier controls of a test server; defaults to production behavior.
    #[cfg(any(test, feature = "test-support"))]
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
            #[cfg(any(test, feature = "test-support"))]
            bifrost_test_controls: None,
            #[cfg(any(test, feature = "test-support"))]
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
            #[cfg(any(test, feature = "test-support"))]
            bifrost_test_controls,
            #[cfg(any(test, feature = "test-support"))]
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
        #[cfg(any(test, feature = "test-support"))]
        if test_hooks.omit_token_verifier {
            auth.token_verifier = None;
        }
        let process = dependencies.resources.process();
        let operator_pool = dependencies.postgres.operator_pool().ok_or_else(|| {
            ServerBootError::ForgeSchedulerRequired {
                detail: "platform-admin operator pool is unavailable".to_owned(),
            }
        })?;
        let subscriptions = config
            .billing
            .resolve(config.deployment_profile.is_production())?
            .map(|settings| {
                Arc::new(wyrd_server_platform::Subscriptions::new(
                    settings,
                    config.deployment_profile.screened_http(),
                ))
            });
        let journal = match &config.deletion.journal_url {
            Some(url) => Some(dependencies.storage.beside(url).await?),
            None => None,
        };
        let deletions = Arc::new(wyrd_server_platform::WorkspaceDeletions::new(
            Arc::clone(&dependencies.postgres),
            Arc::clone(&dependencies.storage),
            journal,
            config.deletion.backup_retention(),
            subscriptions.as_ref().map(|s| s.free_plan().clone()),
        ));
        // Before any role reads a tenant: a restored database may hold a
        // workspace that was deleted after its backup.
        deletions
            .reapply()
            .await
            .map_err(|error| ServerBootError::Deletions(Box::new(error)))?;
        // Every active tenant holds the whole built-in inventory before any role
        // activates, so a table added to the inventory is backfilled on restart
        // and a failure aborts boot rather than serving a partial tenant.
        wyrd_server_platform::BuiltinTables::new(Arc::clone(&dependencies.catalog))
            .reconcile(&operator_pool)
            .await
            .map_err(Box::new)?;
        let tenant_policies = Arc::new(wyrd_server_auth::TenantPolicies::new(
            config.billing.authority_origin.is_some(),
        ));
        let ingress_admission = tenant_policies.ingress_admission(operator_pool.clone());
        let ingress_budget_observer: Arc<dyn bifrost_oracle::usage::IngressBudgetObserver> =
            Arc::clone(tenant_policies.ingress_budget()) as _;
        let bifrost_inputs = wyrd_server_bifrost::BifrostBuildInputs {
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
            ingress_admission,
            ingress_budget_observer,
        };
        #[cfg(any(test, feature = "test-support"))]
        let composed_bifrost = Box::pin(wyrd_server_bifrost::compose_bifrost_with_test_controls(
            bifrost_inputs,
            bifrost_test_controls,
        ))
        .await?;
        #[cfg(not(any(test, feature = "test-support")))]
        let composed_bifrost = Box::pin(compose_bifrost(bifrost_inputs)).await?;
        let wyrd_server_bifrost::ComposedBifrost {
            bifrost,
            coordination_runtime,
            compaction_runtime,
            data_root,
        } = composed_bifrost;
        if config.telemetry.self_collect_server_traces
            && let Some(replica) = bifrost.node_id()
        {
            bifrost.attach_diagnostics(wyrd_server_outbox::diagnostics::DiagnosticWriter::new(
                replica,
                config.role,
            ));
        }
        attach_human_logins(
            &mut auth,
            &dependencies.postgres,
            &bifrost,
            config,
            kms.clone(),
        );
        let owners = async {
            let gateway = Arc::new(
                Gateway::from_config(
                    config.gateway.clone(),
                    config.deployment_profile,
                    kms.clone(),
                )
                .map_err(|error| ServerBootError::GatewayTransport(error.to_string()))?,
            );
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
            let endpoints = ProviderEndpoints::default();
            #[cfg(any(test, feature = "test-support"))]
            let endpoints = test_hooks.provider_endpoints.clone().unwrap_or(endpoints);
            let verification = Arc::new(Verification::new(
                dependencies.postgres.wyrd().clone(),
                Arc::clone(bifrost.scribe_outbox()),
                process.workloads().clone(),
                blocks,
                config.verification.runtime.execution_timeout,
                OperatorDelivery::new(config.deployment_profile.screened_http(), endpoints),
            ));
            let github = config
                .github
                .resolve(config.deployment_profile.is_production())?
                .map(|settings| {
                    Arc::new(wyrd_server_github::GithubApp::new(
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
            wyrd_server_platform::PlatformTelemetry::new(
                url.as_ref(),
                config.platform_metrics.bearer_token.clone(),
                config.telemetry.operator_sample_ratio().unwrap_or_default(),
                config.telemetry.trace_filter.clone(),
                config.telemetry.self_collect_server_traces,
            )
            .map_err(|message| wyrd_server_foundation::ConfigError::Invalid { message })
        }) {
            Ok(telemetry) => telemetry,
            Err(error) => {
                rollback_roles(&bifrost).await;
                return Err(error.into());
            }
        };
        let operator_secrets = OperatorSecrets::new(kms.clone());
        let auth = wyrd_server_auth::AuthHandles::new(
            Arc::clone(&dependencies.postgres),
            auth,
            Arc::clone(bifrost.scribe_outbox()),
        );
        let state = Self::assembled(crate::state::AppStateInner {
            settings: ServerSettings {
                deployment_profile: config.deployment_profile,
                role: config.role,
                limits: config.limits.into_state(),
                query_profile_retention: config.bifrost.oracle.query_profile_retention(),
            },
            external_mcp: Arc::new(wyrd_server_verification::ExternalMcp::new(
                Arc::clone(&dependencies.postgres),
                operator_secrets.clone(),
                config.deployment_profile.screened_http(),
                config.mcp.network.private_origins.clone(),
            )),
            storage_producer: Arc::new(StorageProducer::new(
                Arc::clone(&dependencies.storage),
                Arc::clone(&dependencies.postgres),
            )),
            postgres: dependencies.postgres,
            storage: dependencies.storage,
            bifrost,
            auth,
            operator_secrets,
            gateway,
            tenant_policies,
            resources: process.clone(),
            verification,
            mcp: Arc::new(Mcp::default()),
            platform_telemetry: Arc::new(platform_telemetry),
            subscriptions,
            deletions,
            github,
            health: Health::default(),
            shutdown_token: shutdown,
            #[cfg(any(test, feature = "test-support"))]
            test_hooks,
        });
        // Registered before the first startup step that can write an object.
        if let Err(error) = state.storage_producer.register().await {
            rollback_roles(&state.bifrost).await;
            return Err(error.into());
        }
        if let Err(error) = state.validate_startup(config, kms).await {
            // A startup that wrote an object whose fact is not yet durable
            // keeps the registration, which then expires as a gap.
            if let Err(error) = state.storage_producer.close().await {
                tracing::warn!(%error, "storage producer could not be closed");
            }
            rollback_roles(&state.bifrost).await;
            return Err(error);
        }
        let mut workers = state.engine_workers(config);
        workers.push((
            "storage_coverage",
            Box::pin(Arc::clone(&state.storage_producer).run(state.shutdown_token.clone())),
        ));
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
        workers.push((
            "short_link_cleanup",
            Box::pin(wyrd_server_analytics::short_link_cleanup_worker(
                Arc::clone(&self.postgres),
                shutdown.clone(),
            )),
        ));
        workers.push((
            "workspace_deletion",
            Box::pin(wyrd_server_platform::workspace_deletion_worker(
                self.platform_state().clone(),
                shutdown.clone(),
            )),
        ));
        if self.subscriptions.is_some() {
            workers.push((
                "subscription_reconcile",
                Box::pin(wyrd_server_platform::subscription_reconcile_worker(
                    self.platform_state().clone(),
                    self.subscription_meter(),
                    shutdown.clone(),
                )),
            ));
        }
        workers.extend(self.auth.directory_worker(postgres, shutdown.clone()));
        workers.push(self.gateway.refresh_worker(postgres, shutdown.clone()));
        workers.extend(
            self.tenant_policies
                .refresh_worker(&self.postgres, shutdown.clone()),
        );
        workers.extend(self.verification.refresh_worker(postgres, shutdown.clone()));
        #[cfg(any(test, feature = "test-support"))]
        let held = self.test_hooks.hold_verification_runner;
        #[cfg(not(any(test, feature = "test-support")))]
        let held = false;
        if config.verification.enabled
            && config.role.runs_queued()
            && !held
            && let Some(runtime) = VerificationRuntime::builder(self.verification_state())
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
async fn rollback_roles(bifrost: &wyrd_server_bifrost::Bifrost) {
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
        public_origin: Arc::new(config.http.public_origin()?),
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
    bifrost: &wyrd_server_bifrost::Bifrost,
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
        let caller = wyrd_server_auth::Caller {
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
        let declared = wyrd_server_registry::cards::service::declare_card(
            state.registry(),
            &caller,
            &key,
            request,
            wyrd_server_registry::cards::resolve::ReactionResources::default(),
        )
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
    peer: &wyrd_server_bifrost::config::BifrostPeerConfig,
) -> Result<Option<BifrostPeerTls>, ServerBootError> {
    Ok(peer
        .read_bundle()
        .map_err(ServerBootError::OraclePeer)?
        .map(|bundle| {
            BifrostPeerTls::new(
                bundle.ca_certificate,
                wyrd_server_foundation::PEER_SERVER_NAME.to_owned(),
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
    profile: wyrd_server_foundation::DeploymentProfile,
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

#[cfg(test)]
mod tests {
    use super::*;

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
        use wyrd_server_bifrost::config::{BifrostRoles, BifrostRuntimeRole as Role};
        use wyrd_server_foundation::ServerTarget;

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

    use wyrd_server_foundation::ServerPostgres;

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
            crate::test_support::test_catalog(),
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
