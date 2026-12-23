//! The process gateway owner.
//!
//! [`Gateway`] retains everything one server's governed gateway needs across
//! calls: the operator configuration tenants' credentials may name, the
//! execution engine every invocation entry shares, the per-tenant admission
//! snapshot cache and its invalidation listener, the in-memory quota usage
//! and its background persistence, the API-key exchange cache, per-tenant
//! metadata recording health, the background price catalog, and the tracker of in-flight call work that
//! shutdown drains.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use wyrd_gateway::GatewayEngine;
use wyrd_kms::WyrdKms;
use wyrd_sql::WyrdPostgres;

use super::catalog::CATALOG_CHANNEL;
use super::snapshots::SNAPSHOT_CHANNEL;
use super::usage::USAGE_CHANNEL;
use super::{GatewayPriceCatalogs, GatewayRecorder, GatewaySnapshots, GatewayUsage};
use wyrd_server_auth::CARD_CHANNEL;
use wyrd_server_auth::GatewayApiKeys;

use crate::config::GatewayConfig;
use wyrd_server_foundation::DeploymentProfile;
use wyrd_server_foundation::EngineWorker;

/// Wait before retrying reloads after a pass in which a snapshot load failed,
/// so failing storage is retried steadily rather than in a tight loop.
const RELOAD_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Boot-time transport or credential-backend initialization failure for [`Gateway`].
#[derive(Debug, thiserror::Error)]
pub enum GatewayBootError {
    /// A secret backend's CA bundle, backend client, or HTTP provider dispatch transport could not be built.
    #[error("gateway transport configuration failed: {0}")]
    Transport(String),
}

/// One server's governed gateway; see the module docs.
pub struct Gateway {
    /// Operator-declared credential bindings and secret backends, shared with
    /// background snapshot reloads.
    config: Arc<GatewayConfig>,
    /// Shared execution engine behind every governed invocation entry.
    engine: GatewayEngine,
    /// Per-tenant admission snapshots, served only while
    /// [`Self::refresh_worker`] hears every gateway configuration change.
    snapshots: Arc<GatewaySnapshots>,
    /// Quota usage admissions charge in memory, persisted and refreshed by
    /// [`Self::refresh_worker`].
    usage: Arc<GatewayUsage>,
    /// Tokens exchanged for Wyrd API keys presented to public gateway
    /// ingress, reused per key for at most 60 seconds and evicted by the
    /// authorization listener.
    api_keys: Arc<GatewayApiKeys>,
    /// Per-tenant call metadata recording health on this replica.
    recorder: GatewayRecorder,
    /// Price catalog revisions, refreshed by [`Self::refresh_worker`] and
    /// shared with snapshot loads that resolve pinned revisions.
    catalogs: Arc<GatewayPriceCatalogs>,
    /// In-flight call execution and accounting, including accounting that
    /// settles after a stream reached its caller.
    tasks: TaskTracker,
}

impl Gateway {
    /// A gateway over `config` executing through `engine`, whose snapshot
    /// loads prepare tenant managed secrets with `kms` (none without
    /// `[kms]`, which leaves them unavailable).
    #[must_use]
    pub fn new(config: GatewayConfig, engine: GatewayEngine, kms: Option<Arc<WyrdKms>>) -> Self {
        let catalogs = Arc::new(GatewayPriceCatalogs::new(config.price_catalog.clone()));
        Self {
            config: Arc::new(config),
            engine,
            snapshots: Arc::new(GatewaySnapshots::new(kms, Arc::clone(&catalogs))),
            catalogs,
            usage: Arc::default(),
            api_keys: Arc::default(),
            recorder: GatewayRecorder::default(),
            tasks: TaskTracker::new(),
        }
    }

    /// The gateway `config` describes: its snapshot loads open managed
    /// secrets with `kms`, and its HTTP provider dispatch screens the
    /// configured endpoints under `profile`.
    ///
    /// Synchronous, but not IO-free: building the credential resolver reads
    /// each configured secret backend's CA bundle once.
    ///
    /// # Errors
    /// Returns [`GatewayBootError::GatewayTransport`] when a secret backend's
    /// CA bundle is unreadable or does not parse, a backend client cannot be
    /// built, or the HTTP provider dispatch transport cannot be built.
    pub fn from_config(
        config: GatewayConfig,
        profile: DeploymentProfile,
        kms: Option<Arc<WyrdKms>>,
    ) -> Result<Self, GatewayBootError> {
        let transport =
            |error: &dyn std::fmt::Display| GatewayBootError::Transport(error.to_string());
        let engine = GatewayEngine::new(
            config
                .credential_resolver()
                .map_err(|error| transport(&error))?,
            wyrd_gateway::DeploymentHealth::default(),
            Arc::new(
                wyrd_gateway::HttpProviderDispatch::new(
                    skald_providers::EndpointPolicy::new(profile.is_production()),
                    config.endpoints.clone(),
                )
                .map_err(|error| transport(&error))?,
            ),
        );
        Ok(Self::new(config, engine, kms))
    }

    /// The operator configuration tenants' credentials may name.
    #[must_use]
    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// The execution engine every invocation entry shares.
    #[must_use]
    pub const fn engine(&self) -> &GatewayEngine {
        &self.engine
    }

    /// The per-tenant admission snapshot cache.
    pub fn snapshots(&self) -> &GatewaySnapshots {
        &self.snapshots
    }

    /// Whether the snapshot cache has no reload queued or running; see
    /// [`GatewaySnapshots::settled`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn snapshots_settled(&self) -> bool {
        self.snapshots.settled()
    }

    /// Invalidation notifications the snapshot cache has received; see
    /// [`GatewaySnapshots::invalidations`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn snapshot_invalidations(&self) -> u64 {
        self.snapshots.invalidations()
    }

    /// The process quota usage.
    pub const fn usage(&self) -> &Arc<GatewayUsage> {
        &self.usage
    }

    /// Per-tenant call metadata recording health on this replica.
    pub const fn recorder(&self) -> &GatewayRecorder {
        &self.recorder
    }

    /// Price catalog revisions for analytics and pinned enforcement.
    pub fn catalogs(&self) -> &GatewayPriceCatalogs {
        &self.catalogs
    }

    /// The API-key exchange cache of public gateway ingress.
    pub const fn api_keys(&self) -> &Arc<GatewayApiKeys> {
        &self.api_keys
    }

    /// The tracker every call's execution and accounting runs on.
    #[must_use]
    pub const fn tasks(&self) -> &TaskTracker {
        &self.tasks
    }

    /// The gateway's background work over `postgres` until `shutdown`: the
    /// snapshot invalidation listener, snapshot reloads, managed-secret
    /// preparation for remote miss loads, quota usage persistence and
    /// refresh, and price catalog refresh. Snapshots serve
    /// only while the listener listens.
    ///
    /// A Card listener on [`CARD_CHANNEL`] drops a named tenant's cached Card
    /// kinds and its API-key exchanges that selected a workload root; a
    /// payload naming no tenant, or a listener reset, drops them all. A
    /// catalog listener on [`CATALOG_CHANNEL`] queues adoption of the latest
    /// stored price catalog revision on each change and reconnect, and a
    /// usage listener on [`USAGE_CHANNEL`] makes a tenant's shared usage view
    /// due for a read when another server's usage of it commits, and every
    /// retained tenant's on reconnect.
    pub fn refresh_worker(
        &self,
        postgres: &WyrdPostgres,
        shutdown: CancellationToken,
    ) -> EngineWorker {
        let postgres = postgres.clone();
        let config = Arc::clone(&self.config);
        let snapshots = Arc::clone(&self.snapshots);
        let usage = Arc::clone(&self.usage);
        let catalogs = Arc::clone(&self.catalogs);
        let api_keys = Arc::clone(&self.api_keys);
        (
            "gateway_snapshot_cache",
            Box::pin(async move {
                let reloads = async {
                    loop {
                        let mut failed = false;
                        for tenant in snapshots.reloads().await {
                            failed |= snapshots.reload(&postgres, &config, tenant).await.is_err();
                        }
                        snapshots.drained();
                        if failed {
                            tokio::time::sleep(RELOAD_RETRY).await;
                        }
                    }
                };
                // One connection hears every Gateway cache's channel, so
                // snapshots serve only while all of them are heard.
                let listener = postgres
                    .listener(SNAPSHOT_CHANNEL)
                    .with_channel(CARD_CHANNEL)
                    .with_channel(CATALOG_CHANNEL)
                    .with_channel(USAGE_CHANNEL);
                let changes = listener.watch_channels(
                    shutdown.clone(),
                    |live| {
                        snapshots.reset(live);
                        snapshots.cards_listening(live);
                        api_keys.evict_all();
                        if live {
                            catalogs.changed();
                        }
                        usage.listening(live);
                    },
                    |channel, payload| match channel {
                        SNAPSHOT_CHANNEL => snapshots.invalidate(payload),
                        CARD_CHANNEL => match snapshots.cards_changed(payload) {
                            Some(tenant) => api_keys.evict_tenant(tenant, true),
                            None => api_keys.evict_all(),
                        },
                        CATALOG_CHANNEL => catalogs.changed(),
                        _ => usage.changed(payload),
                    },
                );
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = changes => {}
                    () = usage.run(&postgres, shutdown.clone()) => {}
                    () = catalogs.run(&postgres, shutdown.clone()) => {}
                    () = reloads => {}
                    () = async { loop { snapshots.prepare_queued().await } } => {}
                }
            }),
        )
    }

    /// Wait until every accepted call's work, including accounting that
    /// settles after its response, has finished or `deadline` passes, then
    /// persist the quota usage it charged to `postgres` within the same
    /// deadline, retrying failed writes until they commit.
    ///
    /// Admission already refuses new calls once the shutdown token is
    /// cancelled; closing the tracker here makes its wait complete once
    /// empty. Returns whether the work drained and its usage was persisted.
    /// Usage that cannot be persisted before the deadline is lost with the
    /// process. Cancelling the wait leaves the tracker closed and its tasks
    /// running.
    pub async fn drain(&self, postgres: &WyrdPostgres, deadline: tokio::time::Instant) -> bool {
        self.tasks.close();
        let drained = tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .is_ok();
        let persisted = tokio::time::timeout_at(deadline, self.usage.drain(postgres))
            .await
            .is_ok();
        if !persisted {
            tracing::warn!("gateway usage was not persisted before the shutdown deadline");
        }
        drained && persisted
    }
}
