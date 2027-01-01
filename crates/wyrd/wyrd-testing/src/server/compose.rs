//! Composition of a test server's production configuration and resources.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use bifrost_oracle::cluster::ClusterRegistry;
use bifrost_oracle::forge::{ForgeClock, ForgeClockControl, ForgeSchedulerTrigger};
use bifrost_oracle::resources::{
    BifrostRole, BifrostRoleResources, BifrostRuntimeResources, ResourceSource,
    SystemResourceSnapshot,
};
use bifrost_oracle::storage::BifrostStorage;
use chrono::Utc;
use tempfile::TempDir;
use uuid::Uuid;
use wyrd_auth::issuance::TokenExchangeSettings;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_runtime::RbacCheck;
use wyrd_server::boot::{BifrostExternalDependencies, StartInputs};
use wyrd_server::state::TestHooks;
use wyrd_server::{AppState, WyrdServerConfig, build_router};
use wyrd_server_bifrost::BifrostTestControls;
use wyrd_server_bifrost::config::{BifrostRuntimeConfig, BifrostRuntimeRole, ForgeRuntimeConfig};
use wyrd_server_bifrost::data_root::BifrostDataRoot;
use wyrd_server_foundation::{ServeMode, ServerPostgres};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::NodeId;
use wyrd_storage::StorageHandle;

use super::{
    HARNESS_NODE_MEMORY_LIMIT_BYTES, TestBifrostPeerTls, WyrdTestServerBuilder,
    WyrdTestServerError, generated_kms, test_gateway_config, test_verification_limits,
};
use crate::bifrost::ForgeObjectStoreControl;
use crate::bifrost::object_reads::ObjectReadProbe;

/// The Forge controls a started server keeps for its journeys.
pub(super) struct ForgeControls {
    /// Hand that moves the manual Forge clock.
    pub(super) clock: ForgeClockControl,
    /// Explicit wake of the production scheduler.
    pub(super) scheduler_trigger: ForgeSchedulerTrigger,
    /// Object store control, when the server runs a Forge role.
    pub(super) object_store: Option<Arc<ForgeObjectStoreControl>>,
}

impl WyrdTestServerBuilder {
    /// Opens the runtime Postgres pools over `fixture`, through the stall proxy
    /// when a journey asked for one.
    ///
    /// The Wyrd and Vala pools connect one after the other. When either fails,
    /// or this is dropped between them, a pool already opened is closed with
    /// it. Connecting writes nothing to the fixture, so calling this again
    /// opens a fresh pair.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when a DSN cannot be routed or a
    /// pool cannot connect.
    pub(super) async fn runtime_postgres(
        &self,
        fixture: &PgFixture,
    ) -> Result<ServerPostgres, WyrdTestServerError> {
        let (runtime_wyrd, runtime_vala) = match &self.postgres_proxy_for_test {
            Some(proxy) => {
                let dsns = fixture
                    .runtime_dsns()
                    .map_err(|error| WyrdTestServerError::Start(error.to_string()))
                    .and_then(|dsns| {
                        proxy
                            .route(&dsns)
                            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
                    })?;
                let wyrd = wyrd_sql::WyrdPostgres::connect_from_dsns(&dsns).await;
                let vala = vala_sql::ValaPostgres::connect_from_dsns(&dsns).await;
                wyrd.and_then(|wyrd| Ok((wyrd, vala?)))
            }
            None => fixture.fresh_runtime_handles().await,
        }
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        Ok(ServerPostgres::from_parts(runtime_wyrd, runtime_vala))
    }

    /// The directory guard, path and prepared layout of this server's Bifrost
    /// data, in a new temporary directory unless a journey chose one.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when the directory cannot be
    /// created or prepared.
    pub(super) fn prepared_data_root(
        &self,
    ) -> Result<(Arc<TempDir>, PathBuf, BifrostDataRoot), WyrdTestServerError> {
        let data_dir = self.bifrost_data_dir.clone().unwrap_or(Arc::new(
            tempfile::tempdir().map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
        ));
        let bifrost_data_path = self
            .bifrost_data_path
            .clone()
            .unwrap_or_else(|| data_dir.path().to_path_buf());
        let data_root = BifrostDataRoot::prepare(&bifrost_data_path)
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        Ok((data_dir, bifrost_data_path, data_root))
    }

    /// The address `node_id` publishes into cluster membership.
    pub(super) fn advertise_addr(&self, node_id: NodeId) -> String {
        // Must agree with `WyrdTestServer::grpc_url`: the address
        // published into cluster membership is dialed by peer
        // transports, and a TLS transport refuses a peer
        // advertising a plaintext scheme. Membership carries the
        // private peer endpoint, never the public gRPC one. The
        // port is reserved before this point so the advertised
        // value is the address the listener holds. A server
        // without peer mode publishes production's undialable
        // process-local marker instead.
        self.peer_bind.map_or_else(
            || format!("local://{}", node_id.as_uuid()),
            |bind| format!("https://{bind}"),
        )
    }

    /// The Bifrost configuration boot would read, with every bound asked for.
    pub(super) fn bifrost_config(&self) -> BifrostRuntimeConfig {
        // The same configuration boot reads, projected onto the resource
        // policy through the production translation.
        let mut bifrost_config = BifrostRuntimeConfig::default();
        bifrost_config.resources.effective_cpu = self.effective_cpu_cap;
        bifrost_config.resources.oracle_query_slot_limit = self.oracle_query_slot_limit;
        bifrost_config.resources.oracle_partition_scan_bytes = self.oracle_partition_scan_bytes;
        bifrost_config.scribe.coordination_threads = self.scribe_workers.coordination_threads;
        bifrost_config.scribe.ingress_cpu_threads = self.scribe_workers.ingress_cpu_threads;
        bifrost_config.scribe.persistence_cpu_threads = self.scribe_workers.persistence_cpu_threads;
        bifrost_config.scribe.ingest_request_bytes = self.scribe_ingest_limits.max_frame_bytes;
        self.scribe_outbox.apply(&mut bifrost_config.scribe);
        bifrost_config.storage = self.bifrost_storage_io;
        if let Some(oracle) = self.oracle_runtime.clone() {
            bifrost_config.oracle = oracle;
        }
        bifrost_config
    }

    /// Governs the resources of this server's Bifrost roles by `bifrost_config`
    /// over `data_root`'s volumes.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when the policy does not fit the
    /// node or the roles cannot be composed.
    pub(super) fn role_resources(
        &self,
        bifrost_config: &BifrostRuntimeConfig,
        data_root: &BifrostDataRoot,
    ) -> Result<BifrostRoleResources, WyrdTestServerError> {
        let resource_roles = self
            .bifrost_roles
            .iter()
            .map(|role| match role {
                BifrostRuntimeRole::Scribe => BifrostRole::Scribe,
                BifrostRuntimeRole::ForgeCoordinator | BifrostRuntimeRole::ForgeWorker => {
                    BifrostRole::Forge
                }
                BifrostRuntimeRole::Oracle => BifrostRole::Oracle,
            })
            .collect();
        let scratch_root = data_root.oracle_spill().to_path_buf();
        let volume_roots = (!self.bifrost_roles.is_empty()).then(|| data_root.volume_roots());
        let snapshot = self.system_resources.unwrap_or(SystemResourceSnapshot {
            memory_limit_bytes: HARNESS_NODE_MEMORY_LIMIT_BYTES,
            effective_cpu: 4,
            scratch_capacity_bytes: 4 * 1024 * 1024 * 1024,
            scratch_available_bytes: 4 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        });
        let runtime_resources =
            BifrostRuntimeResources::from_snapshot_with_transport_message_limit(
                snapshot,
                bifrost_config.resource_policy(resource_roles, Some(scratch_root), volume_roots),
                self.scribe_ingest_limits.max_frame_bytes,
            )
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        runtime_resources
            .compose_roles()
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))
    }

    /// The one Bifrost storage owner over `storage`, its object reads probed
    /// and its caches charged to `bifrost_resources`.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when the storage policy, backend
    /// or Oracle caches cannot be built.
    ///
    /// # Panics
    /// Panics if the storage owner does not wrap the store it was given.
    pub(super) fn probed_storage(
        &self,
        storage: &StorageHandle,
        bifrost_resources: &BifrostRoleResources,
    ) -> Result<(Arc<BifrostStorage>, Arc<ObjectReadProbe>), WyrdTestServerError> {
        let mut bifrost_storage = BifrostStorage::new(
            storage.backend_config(),
            bifrost_oracle::storage::BifrostStoragePolicy::resolve(
                self.bifrost_storage_io.to_storage_config(),
                u64::try_from(bifrost_resources.plan().managed_memory_bytes).unwrap_or(u64::MAX),
                bifrost_resources.oracle().is_some(),
            )
            .map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
        )
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        let mut object_reads = None;
        bifrost_storage = bifrost_storage.with_objects_for_test(|objects| {
            let probe = ObjectReadProbe::new(objects);
            object_reads = Some(Arc::clone(&probe));
            probe
        });
        let object_reads = object_reads.expect("the probe wraps the store it was given");
        if let Some(oracle) = bifrost_resources.oracle() {
            bifrost_storage = bifrost_storage
                .with_oracle_caches(&oracle.metadata())
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
        }
        Ok((Arc::new(bifrost_storage), object_reads))
    }

    /// The node identity the server composes with.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when a Scribe node's stored
    /// identity cannot be read or created.
    pub(super) fn composed_node_id(
        &self,
        data_root: &BifrostDataRoot,
    ) -> Result<NodeId, WyrdTestServerError> {
        // Mirrors production: a Scribe-bearing node reclaims the identity stored
        // beside its durable volume, so a restarted child is the same node
        // rather than a new one holding another node's WAL.
        Ok(match self.node_id {
            Some(node_id) => node_id,
            None if self.bifrost_roles.contains(&BifrostRuntimeRole::Scribe) => {
                let stored = wyrd_server::boot::node_identity::ScribeNodeIdentityStore::new(
                    data_root.wal().to_path_buf(),
                )
                .load_or_create()
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?;
                NodeId::new(Uuid::from_bytes(*stored.as_bytes()))
            }
            None => NodeId::new(Uuid::now_v7()),
        })
    }

    /// The cluster registry `node_id` joins through `postgres`.
    pub(super) fn cluster_registry(
        &self,
        postgres: &ServerPostgres,
        node_id: NodeId,
    ) -> Arc<ClusterRegistry> {
        let cluster_registry = if let Some(timing) = self.role_timing {
            ClusterRegistry::new_with_role_timing(postgres.vala().clone(), node_id, timing)
        } else {
            ClusterRegistry::new(postgres.vala().clone(), node_id)
        };
        // Mirrors production boot: a server without peer mode serves no
        // private listener, so it offers only its own roles as candidates.
        Arc::new(if self.peer_tls.is_some() {
            cluster_registry
        } else {
            cluster_registry.process_local()
        })
    }

    /// The manual Forge controls over `bifrost_storage`, and the composition
    /// hooks carrying them. Moves the one Forge catalog wrapper out.
    pub(super) fn forge_controls(
        &mut self,
        bifrost_storage: &Arc<BifrostStorage>,
    ) -> (ForgeControls, BifrostTestControls) {
        let forge_config = self.forge_config.take().unwrap_or_default();
        let (forge_clock, clock) = ForgeClock::manual(Utc::now());
        let forge_scheduler_trigger = ForgeSchedulerTrigger::new();
        let forge_object_store = (self
            .bifrost_roles
            .contains(&BifrostRuntimeRole::ForgeCoordinator)
            || self
                .bifrost_roles
                .contains(&BifrostRuntimeRole::ForgeWorker))
        .then(|| ForgeObjectStoreControl::new(bifrost_storage));
        let composed_forge_object_store = forge_object_store
            .as_ref()
            .map(|control| Arc::clone(control) as Arc<dyn bifrost_oracle::forge::ForgeObjectStore>);
        let controls = BifrostTestControls {
            forge_clock,
            forge_scheduler_trigger: forge_scheduler_trigger.clone(),
            forge_completion_observer: self.forge_completion_observer.clone(),
            forge_config: Some(forge_config),
            forge_catalog: self.forge_catalog.take(),
            forge_object_store: composed_forge_object_store,
            scribe_wal_sync_delay: self.wal_sync_delay,
            scribe_geometry: self.scribe_geometry_for_test,
            scribe_persistence_faults: self
                .scribe_persistence_faults_for_test
                .clone()
                .unwrap_or_default(),
            scribe_admission: self.scribe_admission,
            role_timing: self.role_timing,
        };
        let kept = ForgeControls {
            clock,
            scheduler_trigger: forge_scheduler_trigger,
            object_store: forge_object_store,
        };
        (kept, controls)
    }

    /// The server configuration of `tenant`, whose slug is `tenant_slug`, over
    /// `bifrost`, with the guard of a generated `[kms]` key directory.
    ///
    /// Moves out of the builder what only the configuration keeps.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when the gateway, GitHub, KMS or
    /// tenant configuration is invalid.
    pub(super) fn server_config(
        &mut self,
        bifrost: BifrostRuntimeConfig,
        tenant_id: DataTenantId,
        tenant_slug: &str,
    ) -> Result<(WyrdServerConfig, Option<Arc<TempDir>>), WyrdTestServerError> {
        let start = |error: String| WyrdTestServerError::Start(error);
        let mut config = WyrdServerConfig {
            role: self.forge_process_role,
            bifrost,
            ..WyrdServerConfig::default()
        };
        config.forge = ForgeRuntimeConfig {
            maintenance_interval_secs: Some(self.forge_interval.as_secs()),
            ..ForgeRuntimeConfig::default()
        };
        config.gateway = test_gateway_config(tenant_id, self.gateway_vault_backend.clone())?;
        self.configure_http(&mut config)?;
        if let Some(simulator) = &self.billing {
            config.billing = simulator.server_config();
        }
        config.deletion = self.deletion.clone();
        if let Some(endpoints) = self.gateway_endpoints.take() {
            config.gateway.endpoints = *endpoints;
        }
        if let Some(catalog) = self.gateway_price_catalog.take() {
            config.gateway.price_catalog = *catalog;
        }
        if let Some(social) = &self.social {
            config.social = social.clone();
        }
        // Hosted blocks always start, so direct verification runs; only an
        // opted-in server runs the queued runtime over them.
        config.verification.enabled = true;
        config.verification.limits = self
            .verification_limits
            .unwrap_or_else(test_verification_limits);
        if let Some(limits) = self.verification_runtime_limits.take() {
            config.verification.runtime = *limits;
        }
        let (kms, kms_dir) = if let Some(kms) = self.kms.take() {
            (kms, self.kms_dir.take())
        } else {
            let (kms, dir) = generated_kms()?;
            (kms, Some(dir))
        };
        config.kms = kms;
        config.auth.tenant_slug = Some(
            tenant_slug
                .parse()
                .map_err(|error: wyrd_spec::ids::IdError| start(error.to_string()))?,
        );
        config.mcp.registrations = self
            .mcp_registration_cards
            .iter()
            .map(|card| {
                Ok(wyrd_server::config::McpRegistration {
                    tenant_key: tenant_slug
                        .parse()
                        .map_err(|error: wyrd_spec::ids::IdError| start(error.to_string()))?,
                    card: card.clone(),
                })
            })
            .collect::<Result<_, WyrdTestServerError>>()?;
        config
            .trusted_issuers
            .clone_from(&self.trusted_issuer_configs);
        config
            .workload_bindings
            .clone_from(&self.workload_binding_configs);
        if let Some(drain) = self.shutdown_drain_for_test {
            config.shutdown.drain_ms = u64::try_from(drain.as_millis()).unwrap_or(u64::MAX);
        }
        config.metrics.enabled = false;
        config.telemetry.self_collect_server_traces = self.self_collect_server_traces;
        if let Some(platform_metrics) = self.platform_metrics.take() {
            config.platform_metrics = *platform_metrics;
        }
        config.serve.mode = ServeMode::Both;
        Ok((config, kms_dir))
    }

    /// The production start inputs of `config` over `dependencies`, with the
    /// auth, worker and hook overrides moved out of the builder.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when `[kms]` cannot be built, or
    /// the peer TLS bundle's error.
    pub(super) fn start_inputs(
        &mut self,
        config: &WyrdServerConfig,
        dependencies: BifrostExternalDependencies,
        test_controls: BifrostTestControls,
    ) -> Result<StartInputs, WyrdTestServerError> {
        let peer_tls = self
            .peer_tls
            .as_ref()
            .map(TestBifrostPeerTls::bifrost_peer_tls)
            .transpose()?;
        Ok(StartInputs {
            // The test process's allocator is not observed; the ledger
            // is its only pressure reading.
            parent_committed: || 0,
            dependencies,
            signing_key: crate::keys::private_key_pem(),
            kms: wyrd_server::boot::build_kms(config)
                .map_err(|error| WyrdTestServerError::Start(error.to_string()))?,
            verify_settings: self.auth_verify_settings.take().unwrap_or_default(),
            token_exchange: self.access_ttl.map_or_else(
                TokenExchangeSettings::default,
                |access_ttl| TokenExchangeSettings {
                    access_ttl,
                    ..TokenExchangeSettings::default()
                },
            ),
            permission_check: Arc::new(RbacCheck),
            peer_tls,
            worker: self.verification_worker.take().unwrap_or_else(|| {
                Path::new(env!("WYRD_TESTING_PROFILE_DIR"))
                    .join(format!("wyrd-server{}", std::env::consts::EXE_SUFFIX))
            }),
            bifrost_test_controls: Some(test_controls),
            test_hooks: TestHooks {
                mcp_context_probe: self.mcp_context_probe,
                omit_token_verifier: self.omit_token_verifier,
                hold_verification_runner: !self.verification_runtime,
                provider_endpoints: self.provider_endpoints.take(),
            },
        })
    }

    /// The application router over `state`, behind the request gate when a
    /// journey installed one.
    pub(super) fn gated_router(&self, state: &AppState) -> Router {
        let router = build_router(state.clone());
        let Some(gate) = self.request_gate.clone() else {
            return router;
        };
        router.layer(axum::middleware::from_fn(move |request, next| {
            let gate = Arc::clone(&gate);
            gate.middleware(request, next)
        }))
    }

    /// Applies the public origin, TLS, ingress and edge limits asked for to
    /// `config`. A chosen origin wins over the GitHub mock's.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Start`] when a GitHub App test server was
    /// not given its listener address.
    fn configure_http(&self, config: &mut WyrdServerConfig) -> Result<(), WyrdTestServerError> {
        if let Some(mock) = &self.github {
            let (http, _) = self.bind_addrs.ok_or_else(|| {
                WyrdTestServerError::Start("a GitHub App test server must start bound".to_owned())
            })?;
            let public_url = format!("http://{http}");
            mock.set_public_url(&public_url);
            // The mock redirects the browser back to this listener, so it is
            // also the deployment's origin unless a test chose another.
            config.http.public_url = Some(public_url.clone());
            config.github = wyrd_server::config::GithubConfig {
                public_url: Some(public_url),
                ..mock.server_config()
            };
        }
        if let Some(public_url) = self
            .public_url
            .clone()
            .or_else(|| std::env::var("WYRD_PUBLIC_URL").ok())
        {
            config.http.public_url = Some(public_url);
        }
        config.http.tls_dir = self.server_tls.as_ref().map(|tls| tls.dir.clone());
        if let Some((proxies, header)) = &self.trusted_ingress {
            config.http.trusted_ingress.clone_from(proxies);
            config.http.client_address_header = Some(header.clone());
        }
        if let Some(limits) = &self.limits {
            config.limits = wyrd_server::config::LimitsConfig {
                body_bytes: limits.body_bytes,
                audio_upload_bytes: limits.audio_upload_bytes,
                timeout_ms: u64::try_from(limits.timeout.as_millis()).unwrap_or(u64::MAX),
                concurrency: limits.concurrency,
            };
        }
        Ok(())
    }
}
