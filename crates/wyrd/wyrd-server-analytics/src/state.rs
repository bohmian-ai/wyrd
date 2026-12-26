//! Concrete cheaply cloned state for the analytics domain (public query,
//! Bifrost HTTP routes, analytics, usage reads, and RUM).

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::extract::FromRef;
use wyrd_runtime::Permission;
use wyrd_server_auth::audit;
use wyrd_server_auth::{AuthHandles, Caller, TenantPolicies};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::{ServerPostgres, ServerSettings, registry_db_error};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::vala::api::AuditEvent;
use wyrd_sql::TenantConn;
use wyrd_storage::StorageHandle;

/// Shared handles for the analytics domain.
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct AnalyticsState {
    inner: Arc<AnalyticsStateInner>,
    short_link_ttl_secs: Arc<AtomicI64>,
}

impl Deref for AnalyticsState {
    type Target = AnalyticsStateInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// Process-wide handles consumed by query, Bifrost HTTP, analytics, usage, and RUM.
pub struct AnalyticsStateInner {
    /// Scalar settings (profile, role, request limits, query profile retention).
    pub settings: ServerSettings,
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// Shared artifact storage handle (used by RUM source-map lookups).
    pub storage: Arc<StorageHandle>,
    /// Shared Bifrost runtime (Gate, Oracle, Scribe, catalog, controls, outbox).
    pub bifrost: Arc<Bifrost>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Per-process tenant resource policy cache.
    pub tenant_policies: Arc<TenantPolicies>,
}

impl AnalyticsState {
    /// Wrap existing process-wide handles in a shared [`AnalyticsState`].
    #[must_use]
    pub fn new(inner: AnalyticsStateInner) -> Self {
        Self {
            inner: Arc::new(inner),
            short_link_ttl_secs: Arc::new(AtomicI64::new(
                crate::short_links::service::configured_ttl_secs(),
            )),
        }
    }

    /// Return the active fixed short-link expiry duration in seconds.
    #[must_use]
    pub fn short_link_ttl_secs(&self) -> i64 {
        self.short_link_ttl_secs.load(Ordering::Relaxed)
    }

    /// Update the active fixed short-link expiry duration in seconds, clamping
    /// invalid values to the deployment default.
    pub fn set_short_link_ttl_secs(&self, secs: i64) {
        let clamped = crate::short_links::service::validate_ttl_secs(secs);
        self.short_link_ttl_secs.store(clamped, Ordering::Relaxed);
    }

    /// Admit new work using `resources` for `tenant` against its resource
    /// budgets through the shared policy cache.
    ///
    /// # Errors
    /// Returns `WYRD_USAGE_429_BUDGET_EXCEEDED` when an explicit `reject`
    /// budget is exhausted, or `ServiceUnavailable` when policy cannot be read.
    pub async fn admit(
        &self,
        tenant: DataTenantId,
        resources: &[BudgetedResource],
    ) -> Result<(), WyrdError> {
        self.tenant_policies
            .admit(self.postgres.operator_pool().as_ref(), tenant, resources)
            .await
    }

    /// Acquire a tenant-scoped PostgreSQL connection mapped onto the stable
    /// registry unavailability error.
    ///
    /// # Errors
    /// Returns a redacted `WYRD_REGISTRY_*` error when the connection cannot
    /// be opened.
    pub async fn registry_tenant_conn(
        &self,
        tenant_id: DataTenantId,
    ) -> Result<TenantConn<'_>, WyrdError> {
        self.postgres
            .tenant_conn(tenant_id)
            .await
            .map_err(registry_db_error)
    }

    /// Evaluate and audit one receiving permission for `caller`.
    ///
    /// # Errors
    /// Returns the mapped denial error when `caller` lacks `required`.
    pub fn authorize(
        &self,
        caller: &Caller,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        audit::authorize(
            &self.auth,
            self.bifrost.scribe_outbox(),
            caller,
            required,
            operation,
            resource,
        )
    }

    /// Evaluate one receiving permission, stage any denial, and return the
    /// allowed [`AuditEvent`] for enrichment before staging.
    ///
    /// # Errors
    /// Returns the mapped denial error when `caller` lacks `required`.
    pub fn authorize_recording_denial(
        &self,
        caller: &Caller,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<AuditEvent, WyrdError> {
        audit::authorize_recording_denial(
            &self.auth,
            self.bifrost.scribe_outbox(),
            caller,
            required,
            operation,
            resource,
        )
    }
}

impl FromRef<AnalyticsState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &AnalyticsState) -> Self {
        state.auth.clone()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};

    use bifrost_oracle::catalog::BifrostCatalog;
    use secrecy::ExposeSecret;
    use sqlx::types::Json;
    use tempfile::TempDir;
    use wyrd_auth::authority::TenantAuthority;
    use wyrd_auth_verify::{Kid, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::PrincipalId;
    use wyrd_server_auth::{AuthHandles, ServerAuth};
    use wyrd_server_bifrost::Bifrost;
    use wyrd_server_foundation::{
        DeploymentProfile, LimitsConfig, ServerPostgres, ServerSettings, ServerTarget,
    };
    use wyrd_spec::DataTenantId;
    use wyrd_sql::queries::auth::{AuthorityServiceAccount, AuthorityState};
    use wyrd_storage::StorageHandle;
    use wyrd_storage::settings::{BackendConfig, StorageSettings};

    use super::{AnalyticsState, AnalyticsStateInner};

    /// Process-lifetime fixture database, catalog and storage shared by this
    /// crate's unit tests.
    struct Shared {
        fixture: PgFixture,
        _warehouse: TempDir,
        catalog: Arc<BifrostCatalog>,
        storage: Arc<StorageHandle>,
    }

    static SHARED: OnceLock<Shared> = OnceLock::new();

    /// Start the fixture database and open one catalog over local storage.
    ///
    /// # Panics
    /// Panics when a fixture component does not start.
    async fn build_shared() -> Shared {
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
                .expect("default storage policy"),
            )
            .expect("local Bifrost store"),
        );
        let catalog = BifrostCatalog::new(
            fixture.catalog_dsn().expose_secret(),
            bifrost_storage,
            fixture.vala_postgres().clone(),
        )
        .await
        .expect("catalog builds");
        Shared {
            fixture,
            _warehouse: warehouse,
            catalog: Arc::new(catalog),
            storage,
        }
    }

    /// The [`Shared`] fixture, built once on the persistent test runtime.
    ///
    /// # Panics
    /// Panics when the fixture does not start.
    fn shared() -> &'static Shared {
        SHARED.get_or_init(|| {
            std::thread::spawn(|| wyrd_runtime::runtime().block_on(build_shared()))
                .join()
                .expect("shared analytics fixture init")
        })
    }

    /// The tenant the shared fixture seeds.
    pub(crate) fn test_tenant() -> DataTenantId {
        shared().fixture.data_tenant_id()
    }

    /// The shared fixture's Bifrost catalog.
    pub(crate) fn test_catalog() -> Arc<BifrostCatalog> {
        Arc::clone(&shared().catalog)
    }

    /// The shared fixture's pools as a server Postgres owner.
    pub(crate) fn test_server_postgres() -> Arc<ServerPostgres> {
        let s = shared();
        Arc::new(ServerPostgres::from_parts(
            s.fixture.wyrd_postgres().clone(),
            s.fixture.vala_postgres().clone(),
        ))
    }

    /// The shared fixture's local storage handle.
    pub(crate) fn test_storage() -> Arc<StorageHandle> {
        Arc::clone(&shared().storage)
    }

    /// One static public key under key id `test`, which a token verifier needs
    /// to be built.
    ///
    /// # Panics
    /// Panics when the static key does not parse.
    pub(crate) fn shell_decoding_keys() -> HashMap<Kid, Arc<jsonwebtoken::DecodingKey>> {
        let mut keys = HashMap::new();
        keys.insert(
            Kid::new("test").expect("valid kid"),
            Arc::new(
                public_key_from_pem(
                    b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n",
                )
                .expect("valid key"),
            ),
        );
        keys
    }

    /// State over the given handles with an ownerless Bifrost shell.
    ///
    /// # Panics
    /// Panics when a default owner does not build.
    pub(crate) fn shell_state(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        bifrost: Arc<Bifrost>,
    ) -> AnalyticsState {
        let auth = AuthHandles::new(
            Arc::clone(&postgres),
            ServerAuth::default(),
            Arc::clone(bifrost.scribe_outbox()),
        );
        AnalyticsState::new(AnalyticsStateInner {
            settings: ServerSettings {
                deployment_profile: DeploymentProfile::Development,
                role: ServerTarget::Combined,
                limits: LimitsConfig::default(),
                query_profile_retention: std::time::Duration::from_secs(3600),
            },
            postgres,
            storage,
            bifrost,
            auth,
            tenant_policies: Arc::default(),
        })
    }

    pub(crate) fn test_state() -> AnalyticsState {
        let verifier = Arc::new(TokenVerifier::new(
            shell_decoding_keys(),
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        shell_state(
            test_server_postgres(),
            test_storage(),
            Bifrost::test_shell_with_catalog(verifier, test_catalog()),
        )
    }

    /// State over the shared fixture and the recorder its outbox writes into.
    ///
    /// # Panics
    /// Panics when the fixture does not start.
    pub(crate) fn test_state_with_recording_scribe() -> (
        AnalyticsState,
        Arc<wyrd_server_outbox::recording::RecordingScribe>,
    ) {
        let verifier = Arc::new(TokenVerifier::new(
            shell_decoding_keys(),
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        let mut bifrost = Bifrost::test_shell_with_catalog(verifier, test_catalog());
        let scribe = Arc::new(wyrd_server_outbox::recording::RecordingScribe::default());
        Arc::get_mut(&mut bifrost)
            .expect("a freshly built Bifrost shell is unshared")
            .replace_scribe_outbox_for_test(wyrd_server_outbox::ScribeSink::local_outbox(
                Arc::clone(&scribe) as _,
                None,
            ));
        let state = shell_state(test_server_postgres(), test_storage(), bifrost);
        (state, scribe)
    }

    /// Install an authority for `tenant` that knows exactly `users` and
    /// `services` and binds no role.
    ///
    /// # Panics
    /// Panics when the authority does not compile.
    pub(crate) fn admit_accounts(
        state: &AnalyticsState,
        tenant: DataTenantId,
        users: &[PrincipalId],
        services: &[PrincipalId],
    ) {
        let loaded = TenantAuthority::compile(AuthorityState {
            admitted: true,
            revision: 0,
            bindings: Json(Vec::new()),
            memberships: Json(Vec::new()),
            users: Json(users.iter().map(PrincipalId::as_uuid).collect()),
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
}
