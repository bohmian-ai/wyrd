//! Concrete cheaply cloned state for the verification domain.

use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRef;
use tokio_util::sync::CancellationToken;
use wyrd_runtime::resources::ProcessResources;
use wyrd_server_analytics::AnalyticsState;
use wyrd_server_auth::{AuthHandles, OperatorSecrets, TenantPolicies};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::{ServerPostgres, ServerSettings, registry_db_error};
use wyrd_server_gateway::GatewayState;
use wyrd_server_github::{GithubApp, GithubConnections};
use wyrd_server_registry::RegistryState;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_sql::TenantConn;
use wyrd_storage::StorageHandle;

use crate::external_mcp::ExternalMcp;
use crate::runtime::Verification;

/// Shared handles for the verification domain (control plane, runtime workers,
/// hosted blocks, external MCP client, and GitHub PR admission/delivery).
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct VerificationState(Arc<VerificationStateInner>);

impl Deref for VerificationState {
    type Target = VerificationStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Process-wide handles consumed by verification routes, control plane,
/// runtime workers, hosted execution, and GitHub PR admission/delivery.
pub struct VerificationStateInner {
    /// Scalar settings (profile, role, request limits, query profile retention).
    pub settings: ServerSettings,
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// Shared artifact storage handle.
    pub storage: Arc<StorageHandle>,
    /// Shared Bifrost runtime (Gate, Oracle, Scribe outbox, catalog).
    pub bifrost: Arc<Bifrost>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Operator connection credential sealer/opener.
    pub operator_secrets: OperatorSecrets,
    /// Per-process tenant resource policy cache.
    pub tenant_policies: Arc<TenantPolicies>,
    /// Shared process resource ledger and CPU lanes.
    pub resources: ProcessResources,
    /// Shared registry domain state.
    pub registry: RegistryState,
    /// Shared analytics domain state.
    pub analytics: AnalyticsState,
    /// Shared gateway domain state.
    pub gateway_state: GatewayState,
    /// Configured GitHub App; `None` when not configured.
    pub github: Option<Arc<GithubApp>>,
    /// Shared verification runtime capabilities (blocks, submission outbox, health).
    pub verification: Arc<Verification>,
    /// Outbound client to external MCP servers registered as `Mcp` Cards.
    pub external_mcp: Arc<ExternalMcp>,
    /// Shared cancellation token for cooperative shutdown.
    pub shutdown_token: CancellationToken,
}

impl VerificationState {
    /// Wrap existing process-wide handles in a shared [`VerificationState`].
    #[must_use]
    pub fn new(inner: VerificationStateInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Borrow the shared [`RegistryState`].
    #[must_use]
    pub fn registry(&self) -> &RegistryState {
        &self.registry
    }

    /// Borrow the shared [`AnalyticsState`].
    #[must_use]
    pub fn analytics(&self) -> &AnalyticsState {
        &self.analytics
    }

    /// Borrow the shared [`GatewayState`].
    #[must_use]
    pub fn gateway_state(&self) -> &GatewayState {
        &self.gateway_state
    }

    /// Borrow a [`GithubConnections`] service over this state's handles.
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

    /// Decide [`Self::admit`], with a definitive refusal as the inner error.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when policy cannot be read, so nothing was
    /// decided and the work should be retried.
    pub async fn decide(
        &self,
        tenant: DataTenantId,
        resources: &[BudgetedResource],
    ) -> Result<Result<(), WyrdError>, WyrdError> {
        self.tenant_policies
            .decide(self.postgres.operator_pool().as_ref(), tenant, resources)
            .await
    }

    /// Take back the inner owner graph of an unshared test state.
    ///
    /// # Panics
    /// Panics when another clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn into_owners_for_test(self) -> VerificationStateInner {
        Arc::into_inner(self.0)
            .expect("a unit-test verification state is unshared when its owners are taken back")
    }
}

impl FromRef<VerificationState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &VerificationState) -> Self {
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
    use wyrd_runtime::{Permission, PermissionSet, Principal, PrincipalId, PrincipalKind};
    use wyrd_server_analytics::{AnalyticsState, AnalyticsStateInner};
    use wyrd_server_auth::{AuthHandles, Caller, OperatorSecrets, ServerAuth};
    use wyrd_server_bifrost::Bifrost;
    use wyrd_server_foundation::{
        DeploymentProfile, LimitsConfig, ServerPostgres, ServerSettings, ServerTarget,
    };
    use wyrd_server_gateway::{
        Gateway, GatewayConfig, GatewayPriceCatalogConfig, GatewayState, GatewayStateInner,
    };
    use wyrd_server_outbox::ScribeSink;
    use wyrd_server_outbox::recording::RecordingScribe;
    use wyrd_server_registry::{RegistryState, RegistryStateInner};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_storage::StorageHandle;
    use wyrd_storage::settings::{BackendConfig, StorageSettings};

    use super::{VerificationState, VerificationStateInner};
    use crate::external_mcp::ExternalMcp;
    use crate::operators::{OperatorDelivery, ProviderEndpoints};
    use crate::runtime::{RuntimeLimits, Verification};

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
                .expect("shared verification fixture init")
        })
    }

    /// The tenant the shared fixture seeds.
    pub(crate) fn test_tenant() -> DataTenantId {
        shared().fixture.data_tenant_id()
    }

    /// A user of the seeded tenant holding exactly `permissions`.
    pub(crate) fn test_caller(permissions: impl IntoIterator<Item = Permission>) -> Caller {
        let tenant = test_tenant();
        Caller {
            data_tenant_id: tenant,
            principal: Principal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalKind::User,
                tenant,
                PermissionSet::from_iter(permissions),
            ),
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            executed_by: None,
        }
    }

    /// One static public key under key id `test`, which a token verifier needs
    /// to be built.
    ///
    /// # Panics
    /// Panics when the static key does not parse.
    fn shell_decoding_keys() -> HashMap<Kid, Arc<jsonwebtoken::DecodingKey>> {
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

    pub(crate) async fn test_state() -> VerificationState {
        test_state_with_scribe(None)
    }

    /// State over the shared fixture and the recorder its outbox writes into.
    ///
    /// # Panics
    /// Panics when the fixture does not start.
    pub(crate) fn test_state_with_recording_scribe() -> (VerificationState, Arc<RecordingScribe>) {
        let scribe = Arc::new(RecordingScribe::default());
        let state = test_state_with_scribe(Some(Arc::clone(&scribe) as _));
        (state, scribe)
    }

    /// State over the shared fixture whose outbox writes into `scribe`.
    ///
    /// # Panics
    /// Panics when the fixture does not start.
    fn test_state_with_scribe(
        scribe: Option<Arc<dyn bifrost_oracle::contracts::Scribe>>,
    ) -> VerificationState {
        let s = shared();
        let postgres = Arc::new(ServerPostgres::from_parts(
            s.fixture.wyrd_postgres().clone(),
            s.fixture.vala_postgres().clone(),
        ));
        let gateway = Arc::new(
            Gateway::from_config(
                GatewayConfig {
                    price_catalog: GatewayPriceCatalogConfig::offline_for_test(),
                    ..GatewayConfig::default()
                },
                DeploymentProfile::Development,
                None,
            )
            .expect("default test gateway builds"),
        );
        let resources = wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            u64::MAX,
            u64::MAX,
        );
        test_state_over(postgres, gateway, scribe, resources)
    }

    /// Verification state over `postgres` whose nested domains share its
    /// Bifrost, authentication bundle, and `resources`, serving model calls
    /// through `gateway` and recording into `scribe` when given.
    pub(crate) fn test_state_over(
        postgres: Arc<ServerPostgres>,
        gateway: Arc<Gateway>,
        scribe: Option<Arc<dyn bifrost_oracle::contracts::Scribe>>,
        resources: wyrd_runtime::resources::ProcessResources,
    ) -> VerificationState {
        let s = shared();
        let storage = Arc::clone(&s.storage);
        let verifier = Arc::new(TokenVerifier::new(
            shell_decoding_keys(),
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        let mut bifrost = Bifrost::test_shell_with_catalog(verifier, Arc::clone(&s.catalog));
        if let Some(scribe) = scribe {
            Arc::get_mut(&mut bifrost)
                .expect("fresh Bifrost shell is unshared")
                .replace_scribe_outbox_for_test(ScribeSink::local_outbox(scribe, None));
        }
        let settings = ServerSettings {
            deployment_profile: DeploymentProfile::Development,
            role: ServerTarget::Combined,
            limits: LimitsConfig::default(),
            query_profile_retention: std::time::Duration::from_secs(3600),
        };
        let auth = AuthHandles::new(
            Arc::clone(&postgres),
            ServerAuth::default(),
            Arc::clone(bifrost.scribe_outbox()),
        );
        let operator_secrets = OperatorSecrets::new(None);
        let tenant_policies = Arc::default();
        let shutdown_token = CancellationToken::new();
        let registry = RegistryState::new(RegistryStateInner {
            settings,
            postgres: Arc::clone(&postgres),
            storage: Arc::clone(&storage),
            bifrost: Arc::clone(&bifrost),
            auth: auth.clone(),
            tenant_policies: Arc::clone(&tenant_policies),
            github: None,
            shutdown_token: shutdown_token.clone(),
        });
        let analytics = AnalyticsState::new(AnalyticsStateInner {
            settings,
            postgres: Arc::clone(&postgres),
            storage: Arc::clone(&storage),
            bifrost: Arc::clone(&bifrost),
            auth: auth.clone(),
            tenant_policies: Arc::clone(&tenant_policies),
        });
        let gateway_state = GatewayState::new(GatewayStateInner {
            settings,
            postgres: Arc::clone(&postgres),
            storage: Arc::clone(&storage),
            bifrost: Arc::clone(&bifrost),
            auth: auth.clone(),
            tenant_policies: Arc::clone(&tenant_policies),
            resources: resources.clone(),
            gateway,
            shutdown_token: shutdown_token.clone(),
        });
        let verification = Arc::new(Verification::new(
            postgres.wyrd().clone(),
            Arc::clone(bifrost.scribe_outbox()),
            resources.workloads().clone(),
            None,
            RuntimeLimits::default().execution_timeout,
            OperatorDelivery::new(
                DeploymentProfile::Development.screened_http(),
                ProviderEndpoints::default(),
            ),
        ));
        let external_mcp = Arc::new(ExternalMcp::new(
            Arc::clone(&postgres),
            operator_secrets.clone(),
            DeploymentProfile::Development.screened_http(),
            Vec::new(),
        ));
        VerificationState::new(VerificationStateInner {
            settings,
            postgres,
            storage,
            bifrost,
            auth,
            operator_secrets,
            tenant_policies,
            resources,
            registry,
            analytics,
            gateway_state,
            github: None,
            verification,
            external_mcp,
            shutdown_token,
        })
    }
}
