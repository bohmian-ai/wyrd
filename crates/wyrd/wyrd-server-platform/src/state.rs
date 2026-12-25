//! Concrete cheaply cloned state for the platform, auth-flow, admin,
//! principals, operator-connections, and tenant-policy domain.

use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRef;
use bifrost_oracle::forge::Forge as ForgeCoordinator;
use wyrd_server_auth::{AuthHandles, OperatorSecrets, TenantPolicies};
use wyrd_server_bifrost::{Bifrost, Forge};
use wyrd_server_foundation::{ServerPostgres, ServerSettings, registry_db_error};
use wyrd_server_gateway::GatewayState;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_sql::TenantConn;

use crate::platform::telemetry::PlatformTelemetry;
use crate::tenant_policy::{Subscriptions, WorkspaceDeletions};

/// Shared handles for the platform domain.
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct PlatformState(Arc<PlatformStateInner>);

impl Deref for PlatformState {
    type Target = PlatformStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Process-wide handles consumed by platform, auth-flow, admin, principals,
/// operator connections, and tenant-policy routes.
pub struct PlatformStateInner {
    /// Scalar settings (profile, role, request limits, query profile retention).
    pub settings: ServerSettings,
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// Shared Bifrost runtime (Scribe outbox, catalog, Forge coordinator, Oracle).
    pub bifrost: Arc<Bifrost>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Operator credential sealing, renewal, and opening over configured KMS.
    pub operator_secrets: OperatorSecrets,
    /// Per-process tenant resource policy cache.
    pub tenant_policies: Arc<TenantPolicies>,
    /// Shared gateway domain state (used by stored-secret maintenance & governance checks).
    pub gateway_state: GatewayState,
    /// Platform fleet metrics and server diagnostic reads.
    pub platform_telemetry: Arc<PlatformTelemetry>,
    /// The deployment's billing authority; `None` when not configured, which
    /// mounts no subscription route.
    pub subscriptions: Option<Arc<Subscriptions>>,
    /// The owner of workspace deletion and its decision journal.
    pub deletions: Arc<WorkspaceDeletions>,
}

impl PlatformState {
    /// Wrap existing process-wide handles in a shared [`PlatformState`].
    #[must_use]
    pub fn new(inner: PlatformStateInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Borrow the shared [`GatewayState`].
    #[must_use]
    pub fn gateway_state(&self) -> &GatewayState {
        &self.gateway_state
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

    /// Borrow the retained Forge coordinator handle, when this process runs Forge.
    #[must_use]
    pub fn forge_handle(&self) -> Option<&Arc<ForgeCoordinator>> {
        self.bifrost.forge().and_then(Forge::coordinator)
    }

    /// Share a complete owner graph a unit test assembled itself.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn from_owners_for_test(inner: PlatformStateInner) -> Self {
        Self::new(inner)
    }

    /// Take back the inner owner graph of an unshared test state.
    ///
    /// # Panics
    /// Panics when another clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn into_owners_for_test(self) -> PlatformStateInner {
        Arc::into_inner(self.0)
            .expect("a unit-test platform state is unshared when its owners are taken back")
    }

    /// Apply `change` to an unshared test state and re-wrap it.
    ///
    /// # Panics
    /// Panics when another clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_owners_for_test(self, change: impl FnOnce(&mut PlatformStateInner)) -> Self {
        let mut owners = self.into_owners_for_test();
        change(&mut owners);
        Self::new(owners)
    }
}

impl FromRef<PlatformState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &PlatformState) -> Self {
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
    use wyrd_runtime::{Permission, PermissionSet, PrincipalId};
    use wyrd_server_auth::{AuthHandles, OperatorSecrets, PlatformCaller, ServerAuth};
    use wyrd_server_bifrost::Bifrost;
    use wyrd_server_foundation::{
        DeploymentProfile, LimitsConfig, ServerPostgres, ServerSettings, ServerTarget,
    };
    use wyrd_server_gateway::{
        Gateway, GatewayConfig, GatewayPriceCatalogConfig, GatewayState, GatewayStateInner,
    };
    use wyrd_server_outbox::ScribeSink;
    use wyrd_server_outbox::recording::RecordingScribe;
    use wyrd_spec::request_id::RequestId;
    use wyrd_storage::StorageHandle;
    use wyrd_storage::settings::{BackendConfig, StorageSettings};

    use super::{PlatformState, PlatformStateInner};
    use crate::platform::telemetry::PlatformTelemetry;
    use crate::tenant_policy::WorkspaceDeletions;

    /// Process-lifetime fixture database, catalog and storage shared by this
    /// crate's unit tests.
    struct Shared {
        _fixture: PgFixture,
        _warehouse: TempDir,
        catalog: Arc<BifrostCatalog>,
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
            _fixture: fixture,
            _warehouse: warehouse,
            catalog: Arc::new(catalog),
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
                .expect("shared platform fixture init")
        })
    }

    /// The shared fixture's Bifrost catalog.
    pub(crate) fn test_catalog() -> Arc<BifrostCatalog> {
        Arc::clone(&shared().catalog)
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

    /// Owners over the given handles with an ownerless Bifrost shell.
    ///
    /// # Panics
    /// Panics when a default owner does not build.
    pub(crate) fn test_owners(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        catalog: Arc<BifrostCatalog>,
    ) -> PlatformStateInner {
        let verifier = Arc::new(TokenVerifier::new(
            shell_decoding_keys(),
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        let bifrost = Bifrost::test_shell_with_catalog(verifier, catalog);
        build_owners(postgres, storage, bifrost)
    }

    /// The [`test_owners`] of a replica serving `gateway`, whose one
    /// authentication bundle opens stored secrets through `kms`.
    pub(crate) fn owners_over_gateway(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        catalog: Arc<BifrostCatalog>,
        gateway: Arc<Gateway>,
        kms: Option<Arc<wyrd_kms::WyrdKms>>,
    ) -> PlatformStateInner {
        let mut owners = test_owners(postgres, storage, catalog);
        let mut nested = owners.gateway_state.into_owners_for_test();
        owners.auth.auth_mut_for_test().kms = kms;
        nested.auth = owners.auth.clone();
        nested.gateway = gateway;
        owners.gateway_state = GatewayState::new(nested);
        owners
    }

    /// State over the given handles with an ownerless Bifrost shell.
    ///
    /// # Panics
    /// Panics when a default owner does not build.
    pub(crate) fn test_app_state(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        catalog: Arc<BifrostCatalog>,
    ) -> PlatformState {
        PlatformState::new(test_owners(postgres, storage, catalog))
    }

    /// State over `fixture`'s own database and a temporary storage root.
    ///
    /// # Panics
    /// Panics when the storage root or signer cannot be created.
    pub(crate) fn fixture_state(fixture: &PgFixture) -> PlatformState {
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
            test_catalog(),
        )
    }

    /// Composes every Platform owner over the shared `postgres`, `storage` and
    /// `bifrost`: the Gateway state and authentication handles hold the same
    /// instances, so a decision staged through either reaches one outbox.
    ///
    /// # Panics
    /// Panics when the default offline Gateway configuration does not build.
    fn build_owners(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        bifrost: Arc<Bifrost>,
    ) -> PlatformStateInner {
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
        let resources = wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            u64::MAX,
            u64::MAX,
        );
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
        let deletions = Arc::new(WorkspaceDeletions::new(
            Arc::clone(&postgres),
            Arc::clone(&storage),
            Arc::clone(&storage),
            None,
            None,
        ));
        let gateway_state = GatewayState::new(GatewayStateInner {
            settings,
            postgres: Arc::clone(&postgres),
            storage,
            bifrost: Arc::clone(&bifrost),
            auth: auth.clone(),
            tenant_policies: Arc::clone(&tenant_policies),
            resources,
            gateway,
            shutdown_token: CancellationToken::new(),
        });
        PlatformStateInner {
            settings,
            postgres,
            bifrost,
            auth,
            operator_secrets,
            tenant_policies,
            gateway_state,
            platform_telemetry: Arc::new(PlatformTelemetry::default()),
            subscriptions: None,
            deletions,
        }
    }

    /// Replaces `state`'s Scribe outbox with one recording into `scribe`, and
    /// rebinds the authentication handles and Gateway state to it.
    ///
    /// # Panics
    /// Panics when `state`, its Gateway state or its Bifrost is still shared:
    /// the outbox is replaced in place, so each must have one owner.
    pub(crate) fn record_scribe(
        scribe: &Arc<RecordingScribe>,
        state: PlatformState,
    ) -> PlatformState {
        let mut owners = state.into_owners_for_test();
        let mut gw = owners.gateway_state.into_owners_for_test();
        drop(gw.bifrost);
        Arc::get_mut(&mut owners.bifrost)
            .expect("a recorded shell's Bifrost is not yet shared")
            .replace_scribe_outbox_for_test(ScribeSink::local_outbox(
                Arc::clone(scribe) as _,
                None,
            ));
        gw.bifrost = Arc::clone(&owners.bifrost);
        gw.auth = gw
            .auth
            .rebound_for_test(&gw.postgres, gw.bifrost.scribe_outbox());
        owners.auth = owners
            .auth
            .rebound_for_test(&owners.postgres, owners.bifrost.scribe_outbox());
        owners.gateway_state = GatewayState::new(gw);
        PlatformState::new(owners)
    }

    /// `state` recording into a new [`RecordingScribe`], returned beside it so
    /// a test can read what was staged.
    ///
    /// # Panics
    /// Panics under the same exclusive-ownership conditions as
    /// [`record_scribe`].
    pub(crate) fn attach_recording_scribe(
        state: PlatformState,
    ) -> (PlatformState, Arc<RecordingScribe>) {
        let scribe = Arc::new(RecordingScribe::default());
        (record_scribe(&scribe, state), scribe)
    }

    /// A platform administrator holding exactly `permissions`.
    pub(crate) fn platform_caller(
        permissions: impl IntoIterator<Item = Permission>,
    ) -> PlatformCaller {
        PlatformCaller {
            context: wyrd_runtime::AuthContext::from(wyrd_runtime::PlatformPrincipal::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_spec::auth::PrincipalKindTag::GlobalAdmin,
                PermissionSet::from_iter(permissions),
            )),
            credential_id: None,
            browser: None,
            request_id: RequestId::now_v7(),
        }
    }

    /// Every SQL statement sqlx executed on one test's thread, in order.
    pub(crate) struct StatementLog(pub(crate) Vec<String>);

    /// Process-wide record of executed statements and the thread that ran each.
    #[derive(Default)]
    struct StatementRecorder(std::sync::Mutex<Vec<(std::thread::ThreadId, String)>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for &'static StatementRecorder {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            /// The statement text one `sqlx::query` event carries.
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
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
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
        /// Run `work` and return the statements this thread executed meanwhile.
        ///
        /// # Panics
        /// Panics when another global tracing subscriber is already installed.
        pub(crate) async fn capture<T>(work: impl std::future::Future<Output = T>) -> (T, Self) {
            use tracing_subscriber::layer::SubscriberExt as _;
            static RECORDER: OnceLock<&'static StatementRecorder> = OnceLock::new();
            let recorder = RECORDER.get_or_init(|| {
                let recorder: &'static StatementRecorder = Box::leak(Box::default());
                tracing::subscriber::set_global_default(
                    tracing_subscriber::registry().with(recorder),
                )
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

        /// Every statement the work itself issued, whatever it reads.
        ///
        /// Only the one leading `COMMIT` of the permission decision that
        /// admits the caller is left out, so any read, write or further
        /// transaction is counted.
        pub(crate) fn product(&self) -> &[String] {
            match self.0.split_first() {
                Some((decision, work)) if decision == "COMMIT" => work,
                _ => &self.0,
            }
        }

        /// The statements naming any of `tables`.
        pub(crate) fn naming(&self, tables: &[&str]) -> Vec<&str> {
            self.0
                .iter()
                .filter(|text| tables.iter().any(|table| text.contains(table)))
                .map(String::as_str)
                .collect()
        }
    }

    /// A file-backed KMS sealing with key `active` and still opening `retained`.
    ///
    /// # Panics
    /// Panics when the key directory or facade cannot be created.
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
}
