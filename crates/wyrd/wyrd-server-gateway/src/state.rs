//! Concrete cheaply cloned state for the governed gateway domain.

use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRef;
use tokio_util::sync::CancellationToken;
use wyrd_runtime::Principal;
use wyrd_runtime::resources::ProcessResources;
use wyrd_server_auth::tenant_policy::ReviewAccess;
use wyrd_server_auth::{AuthHandles, TenantPolicies};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_foundation::{ServerPostgres, ServerSettings};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_storage::StorageHandle;

use crate::owner::Gateway;

/// Shared handles for the governed gateway domain.
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct GatewayState(Arc<GatewayStateInner>);

impl Deref for GatewayState {
    type Target = GatewayStateInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Process-wide handles consumed by gateway administration, invocation,
/// ingress, batches, and capture.
pub struct GatewayStateInner {
    /// Scalar settings (profile, role, HTTP body/upload limits).
    pub settings: ServerSettings,
    /// Pooled PostgreSQL access.
    pub postgres: Arc<ServerPostgres>,
    /// Shared artifact storage handle (captured payload objects and batch files).
    pub storage: Arc<StorageHandle>,
    /// Shared Bifrost runtime (Scribe outbox, catalog, controls).
    pub bifrost: Arc<Bifrost>,
    /// The process authentication bundle, shared with every other domain.
    pub auth: AuthHandles,
    /// Per-process tenant resource policy cache.
    pub tenant_policies: Arc<TenantPolicies>,
    /// Process resource ledger and shared CPU lanes.
    pub resources: ProcessResources,
    /// Shared governed gateway runtime (engine, snapshots, usage, catalogs, tasks).
    pub gateway: Arc<Gateway>,
    /// Shared cancellation token for cooperative shutdown.
    pub shutdown_token: CancellationToken,
}

impl GatewayState {
    /// Wrap existing process-wide handles in a shared [`GatewayState`].
    #[must_use]
    pub fn new(inner: GatewayStateInner) -> Self {
        Self(Arc::new(inner))
    }

    /// Share a complete owner graph a unit test assembled itself.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn from_owners_for_test(inner: GatewayStateInner) -> Self {
        Self::new(inner)
    }

    /// Take back the inner owner graph of an unshared test state.
    ///
    /// # Panics
    /// Panics when another clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn into_owners_for_test(self) -> GatewayStateInner {
        Arc::into_inner(self.0)
            .expect("a unit-test gateway state is unshared when its owners are taken back")
    }

    /// Apply `change` to an unshared test state and re-wrap it.
    ///
    /// # Panics
    /// Panics when another clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_owners_for_test(self, change: impl FnOnce(&mut GatewayStateInner)) -> Self {
        let mut owners = self.into_owners_for_test();
        change(&mut owners);
        Self::new(owners)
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
}

impl FromRef<GatewayState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &GatewayState) -> Self {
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
    use wyrd_server_auth::{AuthHandles, ServerAuth};
    use wyrd_server_bifrost::Bifrost;
    use wyrd_server_foundation::{
        DeploymentProfile, LimitsConfig, ServerPostgres, ServerSettings, ServerTarget,
    };
    use wyrd_server_outbox::ScribeSink;
    use wyrd_server_outbox::recording::RecordingScribe;
    use wyrd_storage::StorageHandle;
    use wyrd_storage::settings::{BackendConfig, StorageSettings};

    use super::{GatewayState, GatewayStateInner};
    use crate::config::{GatewayConfig, GatewayPriceCatalogConfig};
    use crate::owner::Gateway;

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
                .expect("shared gateway fixture init")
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

    /// State over the given handles with an ownerless Bifrost shell.
    ///
    /// # Panics
    /// Panics when a default owner does not build.
    pub(crate) fn test_app_state(
        postgres: Arc<ServerPostgres>,
        storage: Arc<StorageHandle>,
        catalog: Arc<BifrostCatalog>,
    ) -> GatewayState {
        let verifier = Arc::new(TokenVerifier::new(
            shell_decoding_keys(),
            "wyrd",
            WyrdAuthVerifySettings::default(),
        ));
        let bifrost = Bifrost::test_shell_with_catalog(verifier, catalog);
        let stage: Arc<dyn wyrd_runtime::objects::ObjectStage> =
            Arc::new(Arc::clone(bifrost.scribe_outbox()));
        storage.recorder().bind(stage);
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
        let auth = AuthHandles::new(
            Arc::clone(&postgres),
            ServerAuth::default(),
            Arc::clone(bifrost.scribe_outbox()),
        );
        GatewayState::new(GatewayStateInner {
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
            resources: wyrd_runtime::resources::ProcessResources::new(
                std::num::NonZeroUsize::new(4).expect("4"),
                512 * 1024 * 1024,
                512 * 1024 * 1024,
            ),
            gateway,
            shutdown_token: CancellationToken::new(),
        })
    }

    /// Replace `state`'s Scribe outbox with one recording into `scribe`, and
    /// stage its object inventory there too.
    ///
    /// # Panics
    /// Panics when `state` or its Bifrost is still shared.
    pub(crate) fn record_scribe(
        scribe: &Arc<RecordingScribe>,
        state: GatewayState,
    ) -> GatewayState {
        let mut owners = state.into_owners_for_test();
        Arc::get_mut(&mut owners.bifrost)
            .expect("a recorded shell's Bifrost is not yet shared")
            .replace_scribe_outbox_for_test(ScribeSink::local_outbox(
                Arc::clone(scribe) as _,
                None,
            ));
        let stage: Arc<dyn wyrd_runtime::objects::ObjectStage> =
            Arc::new(Arc::clone(owners.bifrost.scribe_outbox()));
        owners.storage.recorder().bind(stage);
        owners.auth = owners
            .auth
            .rebound_for_test(&owners.postgres, owners.bifrost.scribe_outbox());
        GatewayState::new(owners)
    }

    /// `state` recording into a new [`RecordingScribe`], returned beside it.
    ///
    /// # Panics
    /// Panics when `state` or its Bifrost is still shared.
    pub(crate) fn attach_recording_scribe(
        state: GatewayState,
    ) -> (GatewayState, Arc<RecordingScribe>) {
        let scribe = Arc::new(RecordingScribe::default());
        (record_scribe(&scribe, state), scribe)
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

        /// The statements naming any of `tables`.
        pub(crate) fn naming(&self, tables: &[&str]) -> Vec<&str> {
            self.0
                .iter()
                .filter(|text| tables.iter().any(|table| text.contains(table)))
                .map(String::as_str)
                .collect()
        }

        /// The statements up to the first `COMMIT`: one operation's own work.
        pub(crate) fn committed(&self) -> Self {
            let end = self
                .0
                .iter()
                .position(|text| text.trim().eq_ignore_ascii_case("COMMIT"))
                .unwrap_or(self.0.len());
            Self(self.0[..end].to_vec())
        }
    }
}
