//! Shared unit-test scaffolding for `wyrd-server`.
//!
//! `AppState::new` requires a live Redux catalog, and the catalog connects
//! to Postgres at construction. The in-crate unit tests cannot go through the
//! `wyrd-testing` harness (that would be a dependency cycle), so this module
//! stands up one Postgres-backed catalog and shares it across every
//! unit test that only needs a well-formed `AppState`.

use std::sync::{Arc, OnceLock};

use crate::components::health::Health;
use crate::state::{AppState, AppStateInner, TestHooks};
use bifrost_oracle::catalog::BifrostCatalog;
use secrecy::ExposeSecret;
use tempfile::TempDir;
use vala_sql::ValaPostgres;
use wyrd_auth_verify::{TokenVerifier, WyrdAuthVerifySettings};
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_server_auth::{AuthHandles, OperatorSecrets, ServerAuth};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_foundation::{DeploymentProfile, ServerTarget};
use wyrd_server_foundation::{LimitsConfig, ServerSettings};
use wyrd_server_gateway::Gateway;
use wyrd_server_gateway::GatewayConfig;
use wyrd_server_mcp::Mcp;
use wyrd_server_registry::storage::coverage::StorageProducer;
use wyrd_server_verification::Verification;
use wyrd_sql::WyrdPostgres;
use wyrd_storage::StorageHandle;
use wyrd_storage::settings::{BackendConfig, StorageSettings};

/// Owns the repository-managed Postgres fixture and warehouse tempdir for the lifetime of
/// the test process so the shared catalog's connections stay live.
struct SharedCatalog {
    fixture: PgFixture,
    _warehouse: TempDir,
    catalog: Arc<BifrostCatalog>,
    storage: Arc<StorageHandle>,
}

impl SharedCatalog {
    /// Borrow the fixture's Wyrd Postgres handle for typed SQL capabilities.
    fn wyrd_postgres(&self) -> &WyrdPostgres {
        self.fixture.wyrd_postgres()
    }

    /// Borrow the fixture's Vala Postgres handle used by the Redux catalog.
    fn vala_postgres(&self) -> &ValaPostgres {
        self.fixture.vala_postgres()
    }
}

static SHARED: OnceLock<SharedCatalog> = OnceLock::new();

/// Stand up the Postgres-backed catalog. Runs exactly once, driven by
/// [`shared`] on the process-wide persistent runtime.
async fn build_shared() -> SharedCatalog {
    let fixture = PgFixture::start().await.expect("embedded fixture starts");
    let warehouse = tempfile::tempdir().expect("warehouse tempdir");
    let storage = StorageHandle::from_settings(StorageSettings {
        backend: BackendConfig::Local {
            root: warehouse.path().to_path_buf(),
        },
        require_encryption: false,
        presign_ttl: std::time::Duration::from_mins(10),
        part_size_bytes: 16 * 1024 * 1024,
        multipart_threshold_bytes: 100 * 1024 * 1024,
    })
    .await
    .expect("local storage handle");

    let bifrost_storage = Arc::new(
        bifrost_oracle::storage::BifrostStorage::new(
            storage.backend_config(),
            bifrost_oracle::storage::BifrostStoragePolicy::resolve(
                bifrost_oracle::storage::BifrostStorageConfig::default(),
                u64::from(u32::MAX),
                false,
            )
            .expect("the default storage policy is valid"),
        )
        .expect("the local Bifrost store builds"),
    );
    let catalog = BifrostCatalog::new(
        fixture.catalog_dsn().expose_secret(),
        bifrost_storage,
        fixture.vala_postgres().clone(),
    )
    .await
    .expect("Redux catalog builds against repository-managed Postgres");

    SharedCatalog {
        fixture,
        _warehouse: warehouse,
        catalog: Arc::new(catalog),
        storage,
    }
}

/// Borrow the shared catalog, initializing it once on the process-wide
/// persistent Tokio runtime.
///
/// The fixture's `PgPool` connections take reactor affinity from the runtime
/// that establishes them. Each `#[tokio::test]` spins a throwaway runtime, so
/// initializing (or acquiring) on a caller's test runtime would poison the pool
/// the moment that test ends — the symptom is `pool timed out while waiting for
/// an open connection`. Driving init on `wyrd_runtime::runtime()` (a `'static`
/// runtime that outlives every test) from a dedicated thread — so it is safe to
/// call even from inside a `#[tokio::test]` runtime — keeps the pool live for
/// the whole binary. DB-acquiring tests must likewise run on that runtime via
/// `wyrd_runtime::runtime().block_on(..)`.
fn shared() -> &'static SharedCatalog {
    SHARED.get_or_init(|| {
        std::thread::spawn(|| wyrd_runtime::runtime().block_on(build_shared()))
            .join()
            .expect("shared catalog init thread")
    })
}

/// Return a live catalog handle for constructing `AppState` in unit tests.
pub fn test_catalog() -> Arc<BifrostCatalog> {
    Arc::clone(&shared().catalog)
}

/// One static, local-only decoding key for a unit-test [`TokenVerifier`].
///
/// [`TokenVerifier::new`] asserts at least one decoding key, so an `AppState`
/// shell cannot be composed from an empty map. The unit tests reach the service
/// functions with an already-resolved `Caller` and never verify a token, so any
/// well-formed public key satisfies the invariant; this is the same static key
/// the `state` module's shell tests use.
pub(crate) fn shell_decoding_keys()
-> std::collections::HashMap<wyrd_auth_verify::Kid, Arc<jsonwebtoken::DecodingKey>> {
    let mut keys = std::collections::HashMap::new();
    keys.insert(
        wyrd_auth_verify::Kid::new("test").expect("static kid is valid"),
        Arc::new(
            wyrd_auth_verify::public_key_from_pem(
                b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n",
            )
            .expect("static test key is valid"),
        ),
    );
    keys
}

/// The owners of a unit-test application shell over `bifrost`:
/// development settings, default auth, a gateway over the default
/// configuration, and verification with no hosted blocks. A test changes one
/// owner with struct-update syntax and assembles it with
/// [`AppState::from_owners_for_test`].
///
/// # Panics
/// Panics outside a Tokio runtime, because the submission writer task is
/// spawned immediately, or if the default gateway cannot be built.
pub fn shell_owners(
    postgres: Arc<ServerPostgres>,
    storage: Arc<StorageHandle>,
    bifrost: Arc<Bifrost>,
) -> AppStateInner {
    let operator_secrets = OperatorSecrets::default();
    let resources = wyrd_runtime::resources::ProcessResources::new(
        std::num::NonZeroUsize::MIN,
        u64::MAX,
        u64::MAX,
    );
    let verification = Arc::new(Verification::new(
        postgres.wyrd().clone(),
        Arc::clone(bifrost.scribe_outbox()),
        resources.workloads().clone(),
        None,
        wyrd_server_verification::RuntimeLimits::default().execution_timeout,
        wyrd_server_verification::operators::OperatorDelivery::new(
            wyrd_auth_oidc::ScreenedHttp::allowing_internal(),
            wyrd_server_verification::operators::ProviderEndpoints::default(),
        ),
    ));
    let auth = AuthHandles::new(
        Arc::clone(&postgres),
        ServerAuth::default(),
        Arc::clone(bifrost.scribe_outbox()),
    );
    let deletions = Arc::new(wyrd_server_platform::WorkspaceDeletions::new(
        Arc::clone(&postgres),
        Arc::clone(&storage),
        None,
        None,
        None,
    ));
    AppStateInner {
        settings: ServerSettings {
            deployment_profile: DeploymentProfile::Development,
            role: ServerTarget::Combined,
            limits: LimitsConfig::default(),
            query_profile_retention: wyrd_server_bifrost::config::OracleRuntimeConfig::default()
                .query_profile_retention(),
        },
        external_mcp: Arc::new(wyrd_server_verification::ExternalMcp::new(
            Arc::clone(&postgres),
            operator_secrets.clone(),
            wyrd_auth_oidc::ScreenedHttp::allowing_internal(),
            Vec::new(),
        )),
        storage_producer: Arc::new(StorageProducer::new(
            Arc::clone(&storage),
            Arc::clone(&postgres),
        )),
        postgres,
        storage,
        bifrost,
        auth,
        operator_secrets,
        gateway: Arc::new(
            Gateway::from_config(
                GatewayConfig {
                    price_catalog: wyrd_server_gateway::GatewayPriceCatalogConfig::offline_for_test(
                    ),
                    ..GatewayConfig::default()
                },
                DeploymentProfile::Development,
                None,
            )
            .expect("the default gateway builds"),
        ),
        tenant_policies: Arc::default(),
        resources,
        verification,
        mcp: Arc::new(Mcp::default()),
        platform_telemetry: Arc::new(wyrd_server_platform::PlatformTelemetry::default()),
        subscriptions: None,
        deletions,
        github: None,
        health: Health::default(),
        shutdown_token: tokio_util::sync::CancellationToken::new(),
        test_hooks: TestHooks::default(),
    }
}

/// The [`shell_owners`] of a non-Bifrost unit-test shell over `catalog`,
/// whose Bifrost verifies tokens with a static key.
///
/// # Panics
/// See [`shell_owners`].
pub fn test_owners(
    postgres: Arc<ServerPostgres>,
    storage: Arc<StorageHandle>,
    catalog: Arc<BifrostCatalog>,
) -> AppStateInner {
    let verifier = Arc::new(TokenVerifier::new(
        shell_decoding_keys(),
        "wyrd",
        WyrdAuthVerifySettings::default(),
    ));
    shell_owners(
        postgres,
        storage,
        Bifrost::test_shell_with_catalog(verifier, catalog),
    )
}

/// A unit-test application shell over [`test_owners`].
///
/// # Panics
/// See [`test_owners`].
pub fn test_app_state(
    postgres: Arc<ServerPostgres>,
    storage: Arc<StorageHandle>,
    catalog: Arc<BifrostCatalog>,
) -> AppState {
    AppState::from_owners_for_test(test_owners(postgres, storage, catalog))
}

/// Return a server Postgres owner over the shared fixture's exact runtime handles.
pub(crate) fn test_server_postgres() -> Arc<wyrd_server_foundation::ServerPostgres> {
    Arc::new(wyrd_server_foundation::ServerPostgres::from_parts(
        shared().wyrd_postgres().clone(),
        shared().vala_postgres().clone(),
    ))
}

/// Return the process-lifetime local storage handle used by the test catalog.
pub(crate) fn test_storage() -> Arc<StorageHandle> {
    Arc::clone(&shared().storage)
}

/// Return the fixture's seeded data tenant.
///
/// `vala.bifrost_tables.data_tenant_id` carries a FK to `platform.tenants`, and
/// the embedded fixture seeds exactly this one tenant. Unit tests that register
/// a `TenantOwned` table must bind this tenant: a freshly minted `DataTenantId`
/// is absent from `platform.tenants`, so the register INSERT FK-violates.
pub(crate) fn test_tenant() -> wyrd_spec::DataTenantId {
    shared().fixture.data_tenant_id()
}
