//! Concrete cheaply cloned state for the registry domain (Cards, experiments,
//! and storage).

use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRef;
use tokio_util::sync::CancellationToken;
use wyrd_runtime::{Permission, Principal};
use wyrd_server_auth::audit;
use wyrd_server_auth::tenant_policy::ReviewAccess;
use wyrd_server_auth::{AuthHandles, Caller, TenantPolicies};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::{ServerPostgres, ServerSettings, registry_db_error};
use wyrd_server_github::{GithubApp, GithubConnections};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::vala::api::AuditEvent;
use wyrd_sql::TenantConn;
use wyrd_storage::StorageHandle;

/// Shared handles for the registry domain.
///
/// Cloning is one `Arc` reference-count increment. No client, pool, or
/// verifier is reconstructed per request.
#[derive(Clone)]
pub struct RegistryState(Arc<RegistryStateInner>);

impl Deref for RegistryState {
    type Target = RegistryStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Process-wide handles consumed by Cards, experiments, and storage.
pub struct RegistryStateInner {
    /// Scalar settings (profile, role, request timeout limits).
    pub settings: ServerSettings,
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// Process-wide artifact storage handle.
    pub storage: Arc<StorageHandle>,
    /// Shared Bifrost runtime (catalog, Oracle query controls, Scribe outbox).
    pub bifrost: Arc<Bifrost>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Per-process tenant resource policy cache.
    pub tenant_policies: Arc<TenantPolicies>,
    /// Optional configured GitHub App for Repository declaration preflight and
    /// association locking.
    pub github: Option<Arc<GithubApp>>,
    /// Cooperative process shutdown token.
    pub shutdown_token: CancellationToken,
}

impl RegistryState {
    /// Wrap existing process-wide handles in a shared [`RegistryState`].
    #[must_use]
    pub fn new(inner: RegistryStateInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Borrow a [`GithubConnections`] service over this domain's handles.
    #[must_use]
    pub fn github_connections(&self) -> GithubConnections<'_> {
        GithubConnections::new(
            &self.postgres,
            &self.auth,
            self.bifrost.scribe_outbox(),
            self.github.as_deref(),
            self.settings.role,
        )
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

    /// Admits any request of `principal` against its workspace's unpaid
    /// subscription, reads included; see [`TenantPolicies::admit_caller`].
    ///
    /// # Errors
    /// As [`TenantPolicies::admit_caller`].
    pub async fn admit_caller(&self, principal: &Principal) -> Result<(), WyrdError> {
        self.tenant_policies
            .admit_caller(
                self.postgres.operator_pool().as_ref(),
                principal,
                ReviewAccess::None,
            )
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

impl FromRef<RegistryState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &RegistryState) -> Self {
        state.auth.clone()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};

    use bifrost_oracle::catalog::BifrostCatalog;
    use secrecy::ExposeSecret;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wyrd_auth_verify::{Kid, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::Permission;
    use wyrd_server_auth::{AuthHandles, Caller, ServerAuth};
    use wyrd_server_bifrost::Bifrost;
    use wyrd_server_foundation::{
        DeploymentProfile, LimitsConfig, ServerPostgres, ServerSettings, ServerTarget,
    };
    use wyrd_storage::StorageHandle;
    use wyrd_storage::settings::{BackendConfig, StorageSettings};

    use super::{RegistryState, RegistryStateInner};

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
                .expect("shared registry fixture init")
        })
    }

    pub(crate) async fn test_state() -> RegistryState {
        let s = shared();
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
        let verifier = Arc::new(TokenVerifier::new(
            keys,
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        let postgres = Arc::new(ServerPostgres::from_parts(
            s.fixture.wyrd_postgres().clone(),
            s.fixture.vala_postgres().clone(),
        ));
        let bifrost = Bifrost::test_shell_with_catalog(verifier, Arc::clone(&s.catalog));
        let auth = AuthHandles::new(
            Arc::clone(&postgres),
            ServerAuth::default(),
            Arc::clone(bifrost.scribe_outbox()),
        );
        RegistryState::new(RegistryStateInner {
            settings: ServerSettings {
                deployment_profile: DeploymentProfile::Development,
                role: ServerTarget::Combined,
                limits: LimitsConfig::default(),
                query_profile_retention: std::time::Duration::from_secs(3600),
            },
            postgres,
            storage: Arc::clone(&s.storage),
            bifrost,
            auth,
            tenant_policies: Arc::default(),
            github: None,
            shutdown_token: CancellationToken::new(),
        })
    }

    /// A user of the seeded tenant holding exactly `permissions`.
    pub(crate) fn test_caller(permissions: impl IntoIterator<Item = Permission>) -> Caller {
        let tenant = shared().fixture.data_tenant_id();
        Caller {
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
}
