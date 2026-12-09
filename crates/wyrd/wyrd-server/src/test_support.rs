//! Shared unit-test scaffolding for `wyrd-server`.
//!
//! `AppState::new` requires a live Redux catalog, and the catalog connects
//! to Postgres at construction. The in-crate unit tests cannot go through the
//! `wyrd-testing` harness (that would be a dependency cycle), so this module
//! stands up one Postgres-backed catalog and shares it across every
//! unit test that only needs a well-formed `AppState`.

use std::sync::{Arc, OnceLock};

use crate::components::auth::ServerAuth;
use crate::components::gateway::Gateway;
use crate::components::health::Health;
use crate::components::operators::secrets::OperatorSecrets;
use crate::config::{DeploymentProfile, GatewayConfig, ServerTarget};
use crate::mcp::Mcp;
use crate::postgres::ServerPostgres;
use crate::state::{AppState, AppStateInner, Bifrost, LimitsConfig, ServerSettings, TestHooks};
use crate::verification::Verification;
use secrecy::ExposeSecret;
use tempfile::TempDir;
use vala_bifrost_redux::catalog::BifrostCatalog;
use vala_sql::ValaPostgres;
use wyrd_auth_verify::{TokenVerifier, WyrdAuthVerifySettings};
use wyrd_dev_fixtures::pg::PgFixture;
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
        vala_bifrost_redux::storage::BifrostStorage::new(
            storage.backend_config(),
            vala_bifrost_redux::storage::BifrostStoragePolicy::resolve(
                vala_bifrost_redux::storage::BifrostStorageConfig::default(),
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
pub async fn test_catalog() -> Arc<BifrostCatalog> {
    Arc::clone(&shared().catalog)
}

/// One static, local-only decoding key for a unit-test [`TokenVerifier`].
///
/// [`TokenVerifier::new`] asserts at least one decoding key, so an `AppState`
/// shell cannot be composed from an empty map. The unit tests reach the service
/// functions with an already-resolved `Caller` and never verify a token, so any
/// well-formed public key satisfies the invariant; this is the same static key
/// the `state` module's shell tests use.
fn shell_decoding_keys()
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
    let verification = Verification::new(
        postgres.wyrd().clone(),
        Arc::clone(bifrost.scribe_outbox()),
        None,
        OperatorSecrets::default(),
        crate::verification::RuntimeLimits::default().execution_timeout,
    );
    AppStateInner {
        settings: ServerSettings {
            deployment_profile: DeploymentProfile::Development,
            role: ServerTarget::Combined,
            limits: LimitsConfig::default(),
            query_profile_retention: crate::config::OracleRuntimeConfig::default()
                .query_profile_retention(),
        },
        external_mcp: crate::mcp::external::ExternalMcp::new(
            Arc::clone(&postgres),
            verification.operator_secrets().clone(),
            wyrd_auth_oidc::ScreenedHttp::allowing_internal(),
            Vec::new(),
        ),
        postgres,
        storage,
        bifrost,
        auth: ServerAuth::default(),
        gateway: Gateway::from_config(
            GatewayConfig {
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                ..GatewayConfig::default()
            },
            DeploymentProfile::Development,
            None,
        )
        .expect("the default gateway builds"),
        tenant_policies: Arc::default(),
        resources: wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            u64::MAX,
            u64::MAX,
        ),
        verification,
        mcp: Mcp::default(),
        platform_telemetry: crate::components::platform::telemetry::PlatformTelemetry::default(),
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
pub(crate) fn test_server_postgres() -> Arc<crate::postgres::ServerPostgres> {
    Arc::new(crate::postgres::ServerPostgres::from_parts(
        shared().wyrd_postgres().clone(),
        shared().vala_postgres().clone(),
    ))
}

/// Return the process-lifetime local storage handle used by the test catalog.
pub(crate) fn test_storage() -> Arc<StorageHandle> {
    Arc::clone(&shared().storage)
}

/// Return the fixture's tenant pool for tests that must persist rows under
/// RLS. Its connections take reactor affinity from the process-wide persistent
/// runtime that initialized the fixture, so DB-acquiring tests must run on that
/// runtime via `wyrd_runtime::runtime().block_on(..)`.
pub(crate) fn test_pool() -> sqlx::PgPool {
    shared().fixture.app_pool().clone()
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

/// Server state over the shared fixture's Postgres, storage, and catalog.
///
/// # Panics
/// Panics when the shared fixture cannot start.
pub(crate) async fn test_state() -> AppState {
    AppState::from_owners_for_test(test_state_owners().await)
}

/// The [`test_owners`] of [`test_state`], for a test that changes one.
///
/// # Panics
/// Panics when the shared fixture cannot start; see [`test_owners`].
pub(crate) async fn test_state_owners() -> AppStateInner {
    test_owners(test_server_postgres(), test_storage(), test_catalog().await)
}

/// Server state over `fixture`'s own Postgres, with the shared catalog and a
/// private local storage root, for a test that seeds rows other tests must not
/// see.
///
/// # Panics
/// Panics when the storage root cannot be created.
pub(crate) async fn fixture_state(fixture: &PgFixture) -> AppState {
    let root = tempfile::tempdir()
        .expect("storage tempdir")
        .keep()
        .join("fixture-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    test_app_state(
        Arc::new(ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        )),
        Arc::new(StorageHandle::new(
            wyrd_storage::LocalSigner::new(root).expect("local signer creates"),
        )),
        test_catalog().await,
    )
}

/// A platform administrator's caller holding exactly `permissions`, as the
/// platform session extractor would hand it to a handler.
///
/// # Panics
/// Panics when a generated UUIDv7 is not a valid request id.
pub(crate) fn platform_caller(
    permissions: impl IntoIterator<Item = wyrd_runtime::Permission>,
) -> crate::components::auth::PlatformCaller {
    crate::components::auth::PlatformCaller {
        context: wyrd_runtime::AuthContext::from(wyrd_runtime::PlatformPrincipal::new(
            wyrd_spec::auth::PrincipalId::new(uuid::Uuid::now_v7()),
            wyrd_spec::auth::PrincipalKindTag::GlobalAdmin,
            wyrd_runtime::permission::PermissionSet::from_iter(permissions),
        )),
        credential_id: None,
        browser: None,
        request_id: wyrd_spec::request_id::RequestId::now_v7(),
    }
}

/// A fresh user in the fixture tenant holding exactly `permissions`.
///
/// # Panics
/// Panics when the shared fixture tenant cannot be resolved.
pub(crate) fn test_caller(
    permissions: impl IntoIterator<Item = wyrd_runtime::Permission>,
) -> crate::components::auth::Caller {
    let tenant = test_tenant();
    crate::components::auth::Caller {
        data_tenant_id: tenant,
        principal: wyrd_runtime::Principal::new(
            wyrd_spec::auth::PrincipalId::new(uuid::Uuid::now_v7()),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            wyrd_runtime::permission::PermissionSet::from_iter(permissions),
        ),
        request_id: wyrd_spec::request_id::RequestId::now_v7(),
        delegation_chain: Vec::new(),
        executed_by: None,
    }
}

/// Install a current authority for `tenant` in which `users` are live
/// User accounts and `services` live Service accounts, none holding any
/// grant, so a token naming them authorizes without a database read.
pub(crate) fn admit_accounts(
    state: &AppState,
    tenant: wyrd_spec::DataTenantId,
    users: &[wyrd_spec::auth::PrincipalId],
    services: &[wyrd_spec::auth::PrincipalId],
) {
    use sqlx::types::Json;
    use wyrd_sql::queries::auth::{AuthorityServiceAccount, AuthorityState};
    let loaded = wyrd_auth::authority::TenantAuthority::compile(AuthorityState {
        revision: 0,
        bindings: Json(Vec::new()),
        memberships: Json(Vec::new()),
        users: Json(
            users
                .iter()
                .map(wyrd_spec::auth::PrincipalId::as_uuid)
                .collect(),
        ),
        service_accounts: Json(
            services
                .iter()
                .map(|id| AuthorityServiceAccount {
                    id: id.as_uuid(),
                    principal_kind: "service".to_owned(),
                    restriction_kind: None,
                    restriction_name: None,
                })
                .collect(),
        ),
        api_keys: Json(Vec::new()),
    })
    .expect("an empty authority compiles");
    let generation = state.auth.authority.generation();
    state.auth.authority.install(tenant, generation, loaded);
}

/// The library test binary's allocator: the system allocator plus a count of
/// the bytes each thread requests, so a test can observe whether a workflow
/// allocates a payload-sized buffer.
pub(crate) struct CountingAllocator;

thread_local! {
    /// Bytes this thread has requested from [`CountingAllocator`].
    static ALLOCATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl CountingAllocator {
    /// Runs `work` and returns its result with the bytes this thread
    /// requested meanwhile, growth included and frees not subtracted.
    pub(crate) fn measure<T>(work: impl FnOnce() -> T) -> (T, usize) {
        let before = ALLOCATED.get();
        let result = work();
        (result, ALLOCATED.get() - before)
    }

    /// Adds `bytes` to this thread's count; a no-op once the thread's
    /// storage is gone.
    fn charge(bytes: usize) {
        let _ = ALLOCATED.try_with(|count| count.set(count.get() + bytes));
    }
}

// SAFETY: every method forwards its arguments unchanged to `System` and
// returns what `System` returned; counting touches only a const-initialized
// thread-local `Cell` with no destructor.
#[expect(
    unsafe_code,
    reason = "a global allocator is unsafe; the counting it adds is safe"
)]
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: `ptr` came from `System` with this same `layout`.
        unsafe { std::alloc::System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::charge(layout.size());
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Self::charge(new_size);
        // SAFETY: the caller's `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }
}

/// A `file` stored-secret facade whose active key `k{active}` and each
/// retained key `k{seed}` hold the repeated `seed` byte, built through
/// production [`WyrdKms::new`].
///
/// Equal seeds name equal keys, so two facades built with the same seeds
/// open each other's envelopes the way two replicas sharing `[kms]` do.
///
/// # Panics
/// Panics when the temporary key directory cannot be written or the
/// configuration does not validate.
pub(crate) fn seeded_kms(active: u8, retained: &[u8]) -> Arc<wyrd_kms::WyrdKms> {
    use base64::Engine as _;
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("key directory");
    for seed in std::iter::once(&active).chain(retained) {
        let path = dir.path().join(format!("k{seed}"));
        std::fs::write(
            &path,
            base64::engine::general_purpose::STANDARD.encode([*seed; 32]),
        )
        .expect("key file writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("key file is owner-only");
    }
    let config = wyrd_kms::KmsConfig {
        backend: Some(wyrd_kms::KmsBackendKind::File),
        active_key: Some(format!("k{active}")),
        retained_keys: retained.iter().map(|seed| format!("k{seed}")).collect(),
        key_dir: Some(dir.path().to_path_buf()),
        ..wyrd_kms::KmsConfig::default()
    };
    Arc::new(wyrd_kms::WyrdKms::new(&config, false).expect("file facade builds"))
}

/// Every SQL statement sqlx executed on one test's thread, in order.
///
/// sqlx reports each executed statement as a `sqlx::query` tracing event; a
/// process-wide layer records them with the thread that ran them, and
/// [`StatementLog::capture`] keeps those of its own thread. A test that pins
/// how many statements one operation costs runs on a current-thread
/// runtime, so the statements it awaits run on its thread.
pub(crate) struct StatementLog(pub(crate) Vec<String>);

/// The process-wide recorder behind [`StatementLog`].
#[derive(Default)]
struct StatementRecorder(std::sync::Mutex<Vec<(std::thread::ThreadId, String)>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for &'static StatementRecorder {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        /// The full statement, else its summary when it fits one line.
        #[derive(Default)]
        struct Text {
            summary: String,
            statement: String,
        }
        impl tracing::field::Visit for Text {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                match field.name() {
                    "summary" => value.clone_into(&mut self.summary),
                    "db.statement" => value.trim().clone_into(&mut self.statement),
                    _ => {}
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.record_str(field, format!("{value:?}").trim_matches('"'));
            }
        }
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut text = Text::default();
        event.record(&mut text);
        let text = if text.statement.is_empty() {
            text.summary
        } else {
            text.statement
        };
        self.0
            .lock()
            .expect("statement log lock")
            .push((std::thread::current().id(), text));
    }
}

impl StatementLog {
    /// Runs `work` and returns the statements this thread executed meanwhile.
    ///
    /// # Panics
    /// Panics when another global tracing subscriber is already installed.
    pub(crate) async fn capture<T>(work: impl std::future::Future<Output = T>) -> (T, Self) {
        use tracing_subscriber::layer::SubscriberExt as _;
        static RECORDER: OnceLock<&'static StatementRecorder> = OnceLock::new();
        let recorder = RECORDER.get_or_init(|| {
            let recorder: &'static StatementRecorder = Box::leak(Box::default());
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(recorder))
                .expect("install the statement recorder");
            recorder
        });
        let start = recorder.0.lock().expect("statement log lock").len();
        let output = work.await;
        let thread = std::thread::current().id();
        let statements = recorder.0.lock().expect("statement log lock")[start..]
            .iter()
            .filter(|(ran_on, _)| *ran_on == thread)
            .map(|(_, text)| text.clone())
            .collect();
        (output, Self(statements))
    }

    /// The statements naming any of `tables`, such as `wyrd.gateway_`.
    pub(crate) fn naming(&self, tables: &[&str]) -> Vec<&str> {
        self.0
            .iter()
            .filter(|text| tables.iter().any(|table| text.contains(table)))
            .map(String::as_str)
            .collect()
    }

    /// The statements up to the first `COMMIT`: one operation's own work,
    /// before anything it runs after committing.
    pub(crate) fn committed(&self) -> Self {
        let end = self
            .0
            .iter()
            .position(|text| text.trim().eq_ignore_ascii_case("COMMIT"))
            .unwrap_or(self.0.len());
        Self(self.0[..end].to_vec())
    }
}
