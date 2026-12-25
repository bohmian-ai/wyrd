//! Shared axum application state.

use std::ops::Deref;
use std::sync::Arc;

#[cfg(any(test, feature = "test-support"))]
use bifrost_oracle::catalog::BifrostCatalog;
#[cfg(any(test, feature = "test-support"))]
use bifrost_oracle::cluster::ClusterRegistry;
use bifrost_oracle::forge::Forge as ForgeCoordinator;
#[cfg(any(test, feature = "test-support"))]
use bifrost_oracle::resources::BifrostRoleResources;
#[cfg(any(test, feature = "test-support"))]
use bifrost_oracle::scribe::ScribeImpl;
use tokio_util::sync::CancellationToken;
use wyrd_server_outbox::ScribeOutbox;
use wyrd_storage::StorageHandle;

use crate::components::health::Health;
use wyrd_server_auth::{AuthHandles, ServerAuth, TenantPolicies};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_gateway::Gateway;
use wyrd_server_github::GithubApp;
use wyrd_server_mcp::Mcp;
use wyrd_server_verification::Verification;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;

use wyrd_server_foundation::registry_db_error;
use wyrd_server_foundation::{ProductionValidationError, ServerSettings};

use wyrd_server_bifrost::{Bifrost, Forge, Oracle, Scribe};

/// Reject production-profile boots where stubs survived assembly.
///
/// Development-profile boots and processes that serve no public API pass
/// unchanged: a dedicated Forge worker constructs no Gate, Scribe, or
/// Oracle surface to authenticate. A production API process must carry
/// a token verifier.
///
/// # Errors
/// Returns [`ProductionValidationError::MissingTokenVerifier`] when a
/// production process serving the API has no token verifier.
pub fn validate_production_settings(
    settings: &ServerSettings,
    bifrost: &Bifrost,
    auth: &ServerAuth,
) -> Result<(), ProductionValidationError> {
    if !settings.deployment_profile.is_production() || !bifrost.serves_api() {
        return Ok(());
    }
    if auth.token_verifier.is_none() {
        return Err(ProductionValidationError::MissingTokenVerifier);
    }
    Ok(())
}

/// Test-tier controls carried by one test server's state.
///
/// Every field defaults to production behavior, and only a test server that
/// explicitly opts in through the `wyrd-testing` builder changes one, so
/// enabling the `test-support` feature never changes a production process.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Default)]
pub struct TestHooks {
    /// Register the test-support MCP context probe in the `/mcp` tool catalog.
    pub mcp_context_probe: bool,
    /// Compose the auth owner without a token verifier, so a journey can
    /// observe the refusal of a server that cannot authenticate.
    pub omit_token_verifier: bool,
    /// Leave the queued verification runtime unstarted while direct
    /// verification still runs, so a journey can observe queued state.
    pub hold_verification_runner: bool,
    /// Send Slack and PagerDuty notifications to these mock providers.
    pub provider_endpoints: Option<wyrd_server_verification::operators::ProviderEndpoints>,
}

/// Process-wide handle registry. One instance is shared by all HTTP handlers.
///
/// Tower clones the middleware stack, and the state each layer holds, on every
/// request, so a clone is one reference-count increment on the shared
/// [`ComposedState`]. [`AppStateInner`] fields read through [`Deref`]. The
/// state is immutable once [`AppState::start`] builds it: every field is a
/// complete owner.
#[derive(Clone)]
pub struct AppState(Arc<ComposedState>);

/// The one allocation behind [`AppState`]: the process owners and every domain
/// state projected from them once at composition.
struct ComposedState {
    /// Process-wide application owners.
    owners: AppStateInner,
    /// Registry domain state.
    registry: wyrd_server_registry::RegistryState,
    /// Analytics domain state.
    analytics: wyrd_server_analytics::AnalyticsState,
    /// Gateway domain state.
    gateway_state: wyrd_server_gateway::GatewayState,
    /// Verification domain state.
    verification_state: wyrd_server_verification::VerificationState,
    /// GitHub domain state.
    github_state: wyrd_server_github::GithubState,
    /// Platform domain state.
    platform_state: wyrd_server_platform::PlatformState,
    /// Inbound `/mcp` adapter state.
    mcp_state: wyrd_server_mcp::McpState,
}

impl Deref for AppState {
    type Target = AppStateInner;

    /// Borrow the shared handles.
    fn deref(&self) -> &AppStateInner {
        &self.0.owners
    }
}

impl AppState {
    /// Borrow the shared [`wyrd_server_registry::RegistryState`] constructed once at composition.
    #[must_use]
    pub fn registry(&self) -> &wyrd_server_registry::RegistryState {
        &self.0.registry
    }

    /// Borrow the shared [`wyrd_server_analytics::AnalyticsState`] constructed once at composition.
    #[must_use]
    pub fn analytics(&self) -> &wyrd_server_analytics::AnalyticsState {
        &self.0.analytics
    }

    /// Borrow the shared [`wyrd_server_gateway::GatewayState`] constructed once at composition.
    #[must_use]
    pub fn gateway_state(&self) -> &wyrd_server_gateway::GatewayState {
        &self.0.gateway_state
    }

    /// Borrow the shared [`wyrd_server_verification::VerificationState`] constructed once at composition.
    #[must_use]
    pub fn verification_state(&self) -> &wyrd_server_verification::VerificationState {
        &self.0.verification_state
    }

    /// Borrow the shared [`wyrd_server_github::GithubState`] constructed once at composition.
    #[must_use]
    pub fn github_state(&self) -> &wyrd_server_github::GithubState {
        &self.0.github_state
    }

    /// Borrow the shared [`wyrd_server_platform::PlatformState`] constructed once at composition.
    #[must_use]
    pub fn platform_state(&self) -> &wyrd_server_platform::PlatformState {
        &self.0.platform_state
    }

    /// The usage owner's measurement of accepted ingress, as the subscription
    /// worker bills it.
    #[must_use]
    pub fn subscription_meter(&self) -> wyrd_server_platform::SubscriptionMeter {
        let analytics = self.analytics().clone();
        Arc::new(move |tenant, bounds| {
            let analytics = analytics.clone();
            Box::pin(async move {
                wyrd_server_analytics::usage::service::UsageReports::new(&analytics)
                    .accepted_between(tenant, &bounds)
                    .await
            })
        })
    }

    /// Borrow the shared [`wyrd_server_mcp::McpState`] constructed once at composition.
    #[must_use]
    pub fn mcp_state(&self) -> &wyrd_server_mcp::McpState {
        &self.0.mcp_state
    }

    /// Borrow a [`wyrd_server_github::GithubConnections`] handle over this process's owners.
    #[must_use]
    pub fn github_connections(&self) -> wyrd_server_github::GithubConnections<'_> {
        wyrd_server_github::GithubConnections::new(
            &self.postgres,
            &self.auth,
            self.bifrost.scribe_outbox(),
            self.github.as_deref(),
            self.settings.role,
        )
    }
}

impl axum::extract::FromRef<AppState> for AuthHandles {
    /// Share the authentication bundle bound at composition.
    fn from_ref(state: &AppState) -> Self {
        state.auth.clone()
    }
}

/// Binds `storage`'s and `bifrost`'s object recorders to `outbox`, the one
/// stage every confirmed object effect is recorded through; a recorder
/// already bound keeps its binding.
pub(crate) fn bind_object_inventory(
    storage: &StorageHandle,
    bifrost: Option<&bifrost_oracle::storage::BifrostStorage>,
    outbox: &Arc<ScribeOutbox>,
) {
    let stage: Arc<dyn wyrd_runtime::objects::ObjectStage> = Arc::new(Arc::clone(outbox));
    storage.recorder().bind(Arc::clone(&stage));
    if let Some(bifrost) = bifrost {
        bifrost.recorder().bind(stage);
    }
}

/// The complete owners [`AppState`] shares.
pub struct AppStateInner {
    /// Values the server runs under: profile, role, and HTTP limits.
    pub settings: ServerSettings,
    /// Composed production Postgres handle. Single DB access path for all routes.
    pub postgres: Arc<ServerPostgres>,
    /// Process-wide artifact storage handle.
    pub storage: Arc<StorageHandle>,
    /// This server's registration as a writer of managed objects.
    pub storage_producer: Arc<wyrd_server_registry::storage::coverage::StorageProducer>,
    /// One composite owner for the complete Bifrost runtime graph, including
    /// the process Scribe outbox.
    pub bifrost: Arc<Bifrost>,
    /// Authentication and authorization: issuance, verification, resolvers,
    /// human and platform logins, and the permission check.
    pub auth: AuthHandles,
    /// Operator credential sealing, renewal, and opening over the configured KMS.
    pub operator_secrets: wyrd_server_auth::OperatorSecrets,
    /// The governed gateway: configuration, engine, caches, and call tasks.
    pub gateway: Arc<Gateway>,
    /// Per-process cache of tenant resource policies and their budget
    /// measurements; admission owners ask it for budget decisions.
    pub tenant_policies: Arc<TenantPolicies>,
    /// The process resource plan every owner composes from: the one memory
    /// ledger and the workload manager that admits and shares work.
    pub resources: wyrd_runtime::resources::ProcessResources,
    /// The verification runtime's process capabilities.
    pub verification: Arc<Verification>,
    /// The `/mcp` surface's in-flight work.
    pub mcp: Arc<Mcp>,
    /// Outbound connections to the external MCP servers tenants registered.
    pub external_mcp: Arc<wyrd_server_verification::ExternalMcp>,
    /// Platform fleet metrics and server diagnostic reads.
    pub platform_telemetry: Arc<wyrd_server_platform::PlatformTelemetry>,
    /// The deployment's billing authority; `None` when not configured, which
    /// mounts no subscription route.
    pub subscriptions: Option<Arc<wyrd_server_platform::Subscriptions>>,
    /// The owner of workspace deletion and its decision journal.
    pub deletions: Arc<wyrd_server_platform::WorkspaceDeletions>,
    /// The deployment's GitHub App; `None` when not configured, which makes
    /// only the GitHub integration unavailable.
    pub github: Option<Arc<GithubApp>>,
    /// Readiness and peer-plane status.
    pub health: Health,
    /// Shared cancellation token for cooperative shutdown.
    pub shutdown_token: CancellationToken,
    /// Test-tier controls; production behavior unless a test opted in.
    #[cfg(any(test, feature = "test-support"))]
    pub test_hooks: TestHooks,
}

impl AppState {
    /// Share `inner`, the complete owner graph [`AppState::start`] or a
    /// test-tier fixture assembled.
    ///
    /// Binds the standalone and Bifrost storage recorders to the process
    /// Scribe outbox, so every confirmed object effect is recorded; a
    /// recorder boot already bound keeps its binding.
    #[must_use]
    pub(crate) fn assembled(inner: AppStateInner) -> Self {
        bind_object_inventory(
            &inner.storage,
            inner.bifrost.bifrost_storage().map(AsRef::as_ref),
            inner.bifrost.scribe_outbox(),
        );
        let registry =
            wyrd_server_registry::RegistryState::new(wyrd_server_registry::RegistryStateInner {
                settings: inner.settings,
                postgres: Arc::clone(&inner.postgres),
                storage: Arc::clone(&inner.storage),
                bifrost: Arc::clone(&inner.bifrost),
                auth: inner.auth.clone(),
                tenant_policies: Arc::clone(&inner.tenant_policies),
                github: inner.github.clone(),
                shutdown_token: inner.shutdown_token.clone(),
            });
        let analytics = wyrd_server_analytics::AnalyticsState::new(
            wyrd_server_analytics::AnalyticsStateInner {
                settings: inner.settings,
                postgres: Arc::clone(&inner.postgres),
                storage: Arc::clone(&inner.storage),
                bifrost: Arc::clone(&inner.bifrost),
                auth: inner.auth.clone(),
                tenant_policies: Arc::clone(&inner.tenant_policies),
            },
        );
        let gateway_state =
            wyrd_server_gateway::GatewayState::new(wyrd_server_gateway::GatewayStateInner {
                settings: inner.settings,
                postgres: Arc::clone(&inner.postgres),
                storage: Arc::clone(&inner.storage),
                bifrost: Arc::clone(&inner.bifrost),
                auth: inner.auth.clone(),
                tenant_policies: Arc::clone(&inner.tenant_policies),
                resources: inner.resources.clone(),
                gateway: Arc::clone(&inner.gateway),
                shutdown_token: inner.shutdown_token.clone(),
            });
        let verification_state = wyrd_server_verification::VerificationState::new(
            wyrd_server_verification::VerificationStateInner {
                settings: inner.settings,
                postgres: Arc::clone(&inner.postgres),
                storage: Arc::clone(&inner.storage),
                bifrost: Arc::clone(&inner.bifrost),
                auth: inner.auth.clone(),
                operator_secrets: inner.operator_secrets.clone(),
                tenant_policies: Arc::clone(&inner.tenant_policies),
                resources: inner.resources.clone(),
                registry: registry.clone(),
                analytics: analytics.clone(),
                gateway_state: gateway_state.clone(),
                github: inner.github.clone(),
                verification: Arc::clone(&inner.verification),
                external_mcp: Arc::clone(&inner.external_mcp),
                shutdown_token: inner.shutdown_token.clone(),
            },
        );
        let github_state =
            wyrd_server_github::GithubState::new(wyrd_server_github::GithubStateInner {
                postgres: Arc::clone(&inner.postgres),
                auth: inner.auth.clone(),
                scribe_outbox: Arc::clone(inner.bifrost.scribe_outbox()),
                github: inner.github.clone(),
                role: inner.settings.role,
                pull_request_webhook: {
                    let verification = verification_state.clone();
                    Arc::new(move |app, tenant, installation_id, delivery, event| {
                        let verification = verification.clone();
                        Box::pin(async move {
                            wyrd_server_verification::GithubPullRequests::new(&verification)
                                .pull_request(&app, tenant, installation_id, &delivery, &event)
                                .await
                                .map(|_| ())
                        })
                    })
                },
                pull_request_review: {
                    let verification = verification_state.clone();
                    Arc::new(move |caller, request, key| {
                        let verification = verification.clone();
                        Box::pin(async move {
                            wyrd_server_verification::GithubPullRequests::new(&verification)
                                .review_pull_request(&caller, &request, &key)
                                .await
                        })
                    })
                },
            });
        let platform_state =
            wyrd_server_platform::PlatformState::new(wyrd_server_platform::PlatformStateInner {
                settings: inner.settings,
                postgres: Arc::clone(&inner.postgres),
                bifrost: Arc::clone(&inner.bifrost),
                auth: inner.auth.clone(),
                operator_secrets: inner.operator_secrets.clone(),
                tenant_policies: Arc::clone(&inner.tenant_policies),
                gateway_state: gateway_state.clone(),
                platform_telemetry: Arc::clone(&inner.platform_telemetry),
                subscriptions: inner.subscriptions.clone(),
                deletions: Arc::clone(&inner.deletions),
            });
        let mcp_state = wyrd_server_mcp::McpState::new(wyrd_server_mcp::McpStateInner {
            mcp: Arc::clone(&inner.mcp),
            registry: registry.clone(),
            analytics: analytics.clone(),
            gateway_state: gateway_state.clone(),
            github_state: github_state.clone(),
            verification_state: verification_state.clone(),
            platform_state: platform_state.clone(),
            shutdown_token: inner.shutdown_token.clone(),
        });
        #[cfg(any(test, feature = "test-support"))]
        let mcp_state = mcp_state.with_context_probe(inner.test_hooks.mcp_context_probe);
        Self(Arc::new(ComposedState {
            owners: inner,
            registry,
            analytics,
            gateway_state,
            verification_state,
            github_state,
            platform_state,
            mcp_state,
        }))
    }

    /// Share a complete owner graph a unit test assembled itself.
    ///
    /// Only the in-crate unit tier and the test harness's ownerless shells
    /// call this; every server, production or test, starts through
    /// [`AppState::start`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn from_owners_for_test(inner: AppStateInner) -> Self {
        Self::assembled(inner)
    }

    /// This unit-test state with `change` applied to its owners.
    ///
    /// # Panics
    /// Panics when a clone of this state is still alive; see
    /// [`Self::into_owners_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_owners_for_test(self, change: impl FnOnce(&mut AppStateInner)) -> Self {
        let mut owners = self.into_owners_for_test();
        change(&mut owners);
        Self::from_owners_for_test(owners)
    }

    /// Take back the owner graph of a unit-test state nothing else shares.
    ///
    /// # Panics
    /// Panics when a clone of this state is still alive.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn into_owners_for_test(self) -> AppStateInner {
        Arc::into_inner(self.0)
            .expect("a unit-test state is unshared when its owners are taken back")
            .owners
    }

    /// Reject production-profile boots where stubs survived assembly; see
    /// [`validate_production_settings`].
    ///
    /// # Errors
    /// Returns [`ProductionValidationError::MissingTokenVerifier`] when a
    /// production process serving the API has no token verifier.
    pub fn production_validate(&self) -> Result<(), ProductionValidationError> {
        validate_production_settings(&self.settings, &self.bifrost, &self.auth)
    }

    /// Borrows the selected Scribe runtime.
    #[must_use]
    pub fn bifrost_ingest(&self) -> Option<&Arc<Scribe>> {
        self.bifrost.scribe()
    }

    /// Get a tenant-scoped Postgres connection for registry operations.
    ///
    /// # Errors
    ///
    /// Returns a redacted `WYRD_REGISTRY_*` unavailability error when the
    /// tenant-scoped connection cannot be acquired.
    pub async fn registry_tenant_conn(
        &self,
        tenant_id: DataTenantId,
    ) -> Result<wyrd_sql::TenantConn<'_>, WyrdError> {
        self.postgres
            .tenant_conn(tenant_id)
            .await
            .map_err(registry_db_error)
    }

    /// Returns the independently optional retained Oracle query subsystem.
    #[must_use]
    pub fn bifrost_query(&self) -> Option<&Arc<Oracle>> {
        self.bifrost.oracle()
    }

    /// Borrow the retained Forge handle for server-owned supervision.
    #[must_use]
    pub(crate) fn forge_handle(&self) -> Option<&Arc<ForgeCoordinator>> {
        self.bifrost.forge().and_then(Forge::coordinator)
    }

    /// Borrow the retained Forge owner from test-tier callers.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn forge(&self) -> Option<&Forge> {
        self.bifrost.forge()
    }

    /// Borrow the retained Redux Forge coordinator for test inspection.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn forge_coordinator(&self) -> Option<&Arc<ForgeCoordinator>> {
        self.bifrost.forge().and_then(Forge::coordinator)
    }

    /// Borrow the shared Bifrost catalog for test-tier fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bifrost_catalog(&self) -> Option<&Arc<BifrostCatalog>> {
        self.bifrost.catalog()
    }

    /// Borrow the shared Bifrost role resources for test-tier fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bifrost_resources(&self) -> Option<&BifrostRoleResources> {
        self.bifrost.resources()
    }

    /// Borrow this node's one Bifrost storage owner for test-tier fixtures.
    ///
    /// Exposed so a journey can assert node identity directly: co-located roles
    /// must observe one pointer, and two simulated nodes must not, even when
    /// they share the same test backend.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bifrost_storage(&self) -> Option<&Arc<bifrost_oracle::storage::BifrostStorage>> {
        self.bifrost.bifrost_storage()
    }

    /// Borrow the Oracle private peer runtime for test-tier transport fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn oracle_peer(&self) -> Option<Arc<wyrd_server_bifrost::oracle::OraclePeerRuntime>> {
        self.bifrost.oracle_peer_service()
    }

    /// Borrow the Oracle owner's shared membership registry for test transport setup.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn oracle_cluster(&self) -> Option<Arc<ClusterRegistry>> {
        self.bifrost.oracle().map(|owner| owner.cluster())
    }

    /// Borrow whichever fenced role owns this node's membership registry.
    ///
    /// A peer-bearing node registers under Oracle, Scribe, or both, and every
    /// co-located role shares one registry, so either owner answers the same
    /// membership. Returns `None` only when this process selected neither
    /// fenced role.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bifrost_cluster_for_test(&self) -> Option<Arc<ClusterRegistry>> {
        self.oracle_cluster()
            .or_else(|| self.bifrost.scribe().map(|owner| owner.cluster()))
    }

    /// Borrow the retained Bifrost Scribe for test-tier harness inspection.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bifrost_scribe_for_test(&self) -> Option<&Arc<ScribeImpl>> {
        self.bifrost.scribe().map(|runtime| runtime.scribe())
    }

    /// Flush the private Scribe runtime for the test harness only.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn flush_scribe_for_test(
        &self,
    ) -> Result<(), bifrost_oracle::contracts::ScribeError> {
        let Some(runtime) = self.bifrost.scribe() else {
            return Err(bifrost_oracle::contracts::ScribeError::Internal {
                detail: "Scribe is not configured".to_owned(),
            });
        };
        runtime.scribe().flush_staged().await.map(|_| ())
    }

    /// Trip the Scribe WAL breaker for a deterministic test-tier probe.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_scribe_wal_disk_full_for_test(&self) -> Result<(), String> {
        let Some(runtime) = self.bifrost.scribe() else {
            return Err("Scribe is not configured".to_owned());
        };
        runtime.scribe().trip_wal_disk_full_for_test();
        Ok(())
    }

    /// Fail the next Scribe WAL sync after its record bytes are written.
    ///
    /// The ambiguous durability faults only the Scribe role; see
    /// [`ScribeImpl::trip_wal_sync_fault_for_test`].
    ///
    /// # Errors
    /// Returns an error when this server hosts no Scribe.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_scribe_wal_sync_fault_for_test(&self) -> Result<(), String> {
        let Some(runtime) = self.bifrost.scribe() else {
            return Err("Scribe is not configured".to_owned());
        };
        runtime.scribe().trip_wal_sync_fault_for_test();
        Ok(())
    }

    /// Release the held Scribe WAL refusal so retirement clears the breaker.
    ///
    /// # Errors
    /// Returns an error when this server hosts no Scribe.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_scribe_wal_disk_full_injection_for_test(&self) -> Result<(), String> {
        let Some(runtime) = self.bifrost.scribe() else {
            return Err("Scribe is not configured".to_owned());
        };
        runtime.scribe().clear_wal_disk_full_injection_for_test();
        Ok(())
    }

    /// Return the bounded Scribe ownership snapshot for test-tier inspection.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scribe_inspection_snapshot_for_test(
        &self,
    ) -> Result<bifrost_oracle::scribe::telemetry::ScribeInspectionSnapshot, String> {
        let Some(runtime) = self.bifrost.scribe() else {
            return Err("Scribe is not configured".to_owned());
        };
        runtime
            .scribe()
            .inspection_snapshot()
            .map_err(|error| error.to_string())
    }
}

/// PostgreSQL-backed application-state ownership proofs.
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::FromRef;
    use wyrd_server_auth::{AuthHandles, ServerAuth};

    use super::AppState;

    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use wyrd_storage::{LocalSigner, StorageHandle};

    use wyrd_server_foundation::ServerPostgres;

    /// The compaction runtime is a single non-`Clone` owner with a nonblocking drop.
    ///
    /// Both halves are load-bearing. Non-`Clone` is what keeps the executor out
    /// of the per-request-cloned state graph, where the last surviving clone
    /// would decide when it dies. A nonblocking drop is what makes that death
    /// legal from the async frame `async fn main` forces on final teardown,
    /// where a joining `Runtime::drop` would panic instead.
    ///
    /// # Panics
    ///
    /// Panics when dropping the owner blocks, or when the inert Forge-absent
    /// owner is not equally safe to drop.
    #[test]
    fn forge_compaction_runtime_shutdowns_background_on_drop() {
        /// Compile-time proof the owner cannot be cloned into the state graph.
        const fn assert_not_clone<T>() {}
        assert_not_clone::<wyrd_server_bifrost::ForgeCompactionRuntime>();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("dedicated compaction runtime builds");
        let owner = wyrd_server_bifrost::ForgeCompactionRuntime::new(Some(runtime));
        assert!(
            owner.handle().is_some(),
            "a composed owner must hand runners a handle"
        );
        // A worker thread parked in a long blocking call is exactly the state a
        // joining drop would wait on, so it is the state this drop must not.
        owner
            .handle()
            .expect("composed handle")
            .spawn_blocking(|| std::thread::sleep(Duration::from_secs(30)));
        let started = std::time::Instant::now();
        drop(owner);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "dropping the compaction runtime must detach its threads, not join them"
        );

        let absent = wyrd_server_bifrost::ForgeCompactionRuntime::new(None);
        assert!(
            absent.handle().is_none(),
            "a process without the Forge worker role has no executor to hand out"
        );
        drop(absent);
    }

    /// Builds one verifier with a real decoding key for shell composition.
    ///
    /// [`super::Bifrost::test_shell`] hands the verifier straight to the Gate
    /// auth interceptor, and `TokenVerifier::new` requires at least one key, so
    /// the shell cannot be composed from an empty key map.
    fn shell_token_verifier() -> Arc<wyrd_auth_verify::TokenVerifier> {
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
        Arc::new(wyrd_auth_verify::TokenVerifier::new(
            keys,
            "wyrd",
            wyrd_auth_verify::WyrdAuthVerifySettings::default(),
        ))
    }

    /// The process composition retains exactly one Gate and its shared owners.
    ///
    /// # Panics
    ///
    /// Panics when a migrated owner is unreachable from [`super::Bifrost`], or
    /// when lifecycle shutdown leaves query admission open — which would let a
    /// draining replica keep admitting reads.
    #[tokio::test]
    async fn bifrost_holds_exactly_one_gate_owner() {
        let bifrost = super::Bifrost::test_shell(shell_token_verifier());

        assert!(bifrost.gate().ensure_query_open().is_ok());
        let _transport = bifrost.transport_admission();
        let _verifier = bifrost.token_verifier();
        assert!(
            bifrost.query_forwarder().is_none(),
            "an ownerless shell composes no forwarder"
        );

        bifrost.begin_shutdown();
        assert!(matches!(
            bifrost.gate().ensure_query_open(),
            Err(wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable)
        ));
    }

    #[tokio::test]
    async fn new_state_has_fresh_cancellation_token() {
        let state = test_state();
        assert!(!state.shutdown_token.is_cancelled());
        state.shutdown_token.cancel();
        assert!(state.shutdown_token.is_cancelled());
    }

    #[tokio::test]
    async fn production_validate_passes_development_profile() {
        let state = test_state();
        assert!(state.production_validate().is_ok());
    }

    /// The production verifier rule applies exactly to processes that serve the API.
    ///
    /// The shell fixture carries no token verifier, which the rule refuses, so
    /// the only reason it validates on a production profile is the
    /// dedicated-worker carve-out: a process with no Scribe and no Oracle
    /// exposes no public surface to authenticate. Asserting both halves is
    /// what keeps the carve-out from silently becoming a hole — if `serves_api`
    /// ever reports true for this shell, the missing verifier must fail it.
    ///
    /// The serving half of the rule needs a state with a real Scribe or Oracle
    /// owner and is proven where such a state exists, not in this unit tier.
    #[tokio::test]
    async fn production_validate_applies_the_stub_rule_only_to_serving_processes() {
        let state = test_state().with_owners_for_test(|owners| {
            owners.settings.deployment_profile =
                wyrd_server_foundation::DeploymentProfile::Production;
        });
        assert!(
            state.auth.token_verifier.is_none(),
            "the shell fixture lacks the verifier the production rule requires"
        );
        assert!(
            !state.bifrost.serves_api(),
            "the shell composes no Scribe and no Oracle, so it serves no public surface"
        );
        assert!(
            state.production_validate().is_ok(),
            "a process that serves no public surface is not refused for a missing verifier"
        );
    }

    /// Every domain shares the one authentication bundle composition bound, and
    /// a root clone shares the whole composed allocation.
    #[tokio::test]
    async fn composed_state_shares_one_auth_bundle_and_one_root() {
        let state = test_state();
        let bound = AuthHandles::from_ref(&state);
        let projections = [
            bound.clone(),
            AuthHandles::from_ref(state.registry()),
            AuthHandles::from_ref(state.analytics()),
            AuthHandles::from_ref(state.gateway_state()),
            AuthHandles::from_ref(state.verification_state()),
            AuthHandles::from_ref(state.github_state()),
            AuthHandles::from_ref(state.platform_state()),
        ];
        for handles in &projections {
            assert!(std::ptr::eq::<ServerAuth>(
                &raw const **handles,
                &raw const *bound
            ));
            assert!(Arc::ptr_eq(
                &handles.public_origin,
                &state.auth.public_origin
            ));
            assert!(Arc::ptr_eq(handles.postgres(), &state.postgres));
            assert!(Arc::ptr_eq(handles.outbox(), state.bifrost.scribe_outbox()));
        }
        assert!(Arc::ptr_eq(&state.0, &state.clone().0));
        drop((bound, projections));
        assert!(!state.into_owners_for_test().shutdown_token.is_cancelled());
    }

    /// Owners cannot be taken back while another clone still serves them.
    #[tokio::test]
    #[should_panic(expected = "a unit-test state is unshared when its owners are taken back")]
    async fn a_live_clone_keeps_the_owners_shared() {
        let state = test_state();
        let _live = state.clone();
        drop(state.into_owners_for_test());
    }

    fn test_state() -> AppState {
        let app_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        let wyrd = wyrd_sql::WyrdPostgres::from_pools(app_pool.clone(), None);
        let vala = vala_sql::ValaPostgres::from_pool(app_pool);
        let postgres = Arc::new(ServerPostgres::from_parts(wyrd, vala));
        let root = tempfile::tempdir().expect("temp dir");
        let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
        crate::test_support::test_app_state(
            postgres,
            Arc::new(StorageHandle::new(signer)),
            crate::test_support::test_catalog(),
        )
    }
}
