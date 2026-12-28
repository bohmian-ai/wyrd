//! Server-side Bifrost composition: Scribe, Forge, Oracle, Gate, and BulkIngest.

use std::sync::Arc;
use std::time::Duration;

use bifrost_oracle::catalog::BifrostCatalog;
use bifrost_oracle::cluster::{BifrostPeerTls, ClusterRegistry, RegisteredRole};
use bifrost_oracle::forge::{
    Forge as ForgeCoordinator, ForgeBuildConfig, ForgeClock, ForgeConfig, ForgeError,
    ForgeLeaderPeer, ForgeObjectStore, ForgeObjects, ForgeTelemetry, ForgeWorker,
    ForgeWorkerConfig,
};
use bifrost_oracle::maintenance::staging_file_channel;
use bifrost_oracle::oracle::dispatcher::{
    OraclePeerTransportDirectory, OraclePeerWorker, ReservationRegistry, TonicOraclePeerTransport,
};
use bifrost_oracle::oracle::{
    Oracle as OracleEngine, OracleBuildConfig, OracleConfig, OracleMemoryResources,
};
use bifrost_oracle::resources::{BifrostRoleResources, OracleClassSplit, ResourcePlan};
use bifrost_oracle::scribe::admission::AdmissionConfig;
use bifrost_oracle::scribe::wal::{WalConfig, WalWriter};
use bifrost_oracle::scribe::{
    ScribeBuildConfig, ScribeExecutionPools, ScribeImpl, ScribeIngressCpuPool,
    ScribePersistenceConfig, ScribePersistenceCpuPool, ScribeWalIoPool,
};
use bifrost_oracle::stream_identity::{NodeId, StreamIdentity, WriterEpoch};
use tokio_util::sync::CancellationToken;
use wyrd_server_foundation::metrics::PROCESS_RESOURCE_PLAN;
use wyrd_server_foundation::{DeploymentProfile, ServerPostgres, ServerTarget};
use wyrd_server_outbox::{ScribeOutbox, ScribeRoute, ScribeSink, ScribeUsageEmitter};
use wyrd_spec::vala::api::{
    NodeId as ClusterNodeId, OracleCapabilitiesV1, QueryClass, ScribeCapabilitiesV1,
};

use crate::config::{
    BifrostRoles, BifrostRuntimeConfig, BifrostRuntimeRole, ForgeRuntimeConfig,
    ScribeRuntimeConfig, load_oracle_admission_translation,
};
use crate::error::BifrostBootError;
use crate::oracle::{
    OracleLifecycleTransport, OraclePeerAuthority, OraclePeerRuntime, PostgresPeerSecurityAudit,
    ReadyOracleForwarder, ReadyOracleForwarderInputs, RegistryTailStreamDiscovery,
    RunningQueryControls, ScribeFragmentExecutor,
};
use crate::query::query_profile_recorder;
use crate::state::{
    Bifrost, BifrostBuildInputs, BifrostComposition, ComposedBifrost, Forge,
    ForgeCompactionRuntime, Oracle, OracleBuildInputs, Scribe, ScribeBuildInputs,
    ScribeCoordinationRuntime,
};

/// Cadence of the leader's Forge maintenance timer when `[forge]` sets no
/// `maintenance_interval_secs`; [`resolve_forge_config`] applies it.
const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_hours(1);
/// Bound on the advisory staging-file wake-up channel that feeds Forge
/// promotion; wake-ups are advisory, so a full channel loses no durable work.
const DEFAULT_HINT_CAPACITY: usize = 1_024;
/// Longest boot waits for the Oracle to finish startup before failing.
const ORACLE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Owns resources created only when the Scribe role is selected.
struct ScribeBootParts {
    /// Recovered Scribe allocation that Gate wraps for ingest.
    scribe: Arc<ScribeImpl>,
    /// Independently fenced Scribe role registered during this boot.
    scribe_role: RegisteredRole,
}

/// Resolve the operator `forge` config section into a `ForgeConfig` plus the
/// scheduler maintenance interval.
///
/// This is the single seam where the promoted operational knobs move from
/// server config into the compiled Forge limit set. Every field starts from
/// [`ForgeConfig::default`] (or [`DEFAULT_MAINTENANCE_INTERVAL`]) and is
/// overridden only when the operator supplied a value, so an empty `[forge]`
/// section yields a `ForgeConfig` byte-identical to the compiled default. The
/// resolved `ForgeConfig` is validated fail-closed downstream by
/// [`Forge::new`], which runs [`ForgeConfig::validate`] and the maintenance
/// interval check; this function performs no validation itself and never
/// panics.
pub fn resolve_forge_config(forge_runtime: &ForgeRuntimeConfig) -> (ForgeConfig, Duration) {
    let base = ForgeConfig::default();
    let config = ForgeConfig {
        orphan_gc_ttl: forge_runtime
            .orphan_gc_ttl_secs
            .map_or(base.orphan_gc_ttl, Duration::from_secs),
        snapshot_retention: forge_runtime.snapshot_retention(),
        orphan_gc_max_list_pages: forge_runtime
            .orphan_gc_max_list_pages
            .unwrap_or(base.orphan_gc_max_list_pages),
        orphan_gc_run_budget: forge_runtime
            .orphan_gc_run_budget_secs
            .map_or(base.orphan_gc_run_budget, Duration::from_secs),
        default_target_file_size_bytes: forge_runtime
            .target_file_size_bytes
            .unwrap_or(base.default_target_file_size_bytes),
        ..base
    };
    let maintenance_interval = forge_runtime
        .maintenance_interval_secs
        .map_or(DEFAULT_MAINTENANCE_INTERVAL, Duration::from_secs);
    (config, maintenance_interval)
}

/// Rejects a Scribe configuration whose largest expanded request exceeds the Bifrost cap.
///
/// The comparison charges nothing and creates no role share: it only proves
/// that one maximum legal expanded request can be held by the single shared
/// cap. Runtime admission charges actual bytes through the same root.
///
/// # Errors
///
/// Returns [`BifrostBootError::Scribe`] when the configured expanded-data
/// ceiling exceeds the detected Bifrost cap.
fn validate_scribe_expanded_request(
    config: ScribeRuntimeConfig,
    cap_bytes: usize,
) -> Result<(), BifrostBootError> {
    let limits = config.ingest_limits();
    let required = limits.expanded_bytes();
    if required > cap_bytes {
        let shortfall = required.saturating_sub(cap_bytes);
        return Err(BifrostBootError::Scribe(format!(
            "scribe configured expanded request requires {required} bytes but the detected \
             Bifrost cap provides {cap_bytes} bytes ({shortfall} bytes short). The requirement \
             scales from scribe.ingest_request_bytes = {request_bytes}. Lower \
             scribe.ingest_request_bytes to fit this node, or raise the node's memory limit \
             (WYRD_BIFROST_MEMORY_LIMIT_BYTES / the container memory limit)",
            request_bytes = limits.max_frame_bytes
        )));
    }
    Ok(())
}

/// Composes the complete immutable Bifrost subsystem graph from injected dependencies.
///
/// # Errors
///
/// Returns [`BifrostBootError`] when built-in table reconciliation, Scribe,
/// Forge, Oracle, role fencing, or request-boundary construction fails before
/// publication; a failure after the storage recorder is bound releases it, so
/// later object mutations through that storage are refused.
///
/// # Panics
///
/// Panics if a Forge compaction runtime owner built around a live runtime
/// yields no handle; construction guarantees one, so this is an invariant.
pub async fn compose_bifrost(
    inputs: BifrostBuildInputs,
) -> Result<ComposedBifrost, BifrostBootError> {
    compose_bifrost_inner(
        inputs,
        #[cfg(any(test, feature = "test-support"))]
        None,
    )
    .await
}

/// Compose the server's Bifrost owner and its background runtimes with
/// optional test-support production-control overrides.
///
/// Production callers invoke [`compose_bifrost`], keeping
/// [`BifrostBuildInputs`] layout-invariant across feature unification.
///
/// # Errors
///
/// Returns [`BifrostBootError`] under the same conditions as
/// [`compose_bifrost`].
///
/// # Panics
///
/// Panics under the same Forge handle invariant as [`compose_bifrost`].
#[cfg(any(test, feature = "test-support"))]
pub async fn compose_bifrost_with_test_controls(
    inputs: BifrostBuildInputs,
    test_controls: Option<crate::state::BifrostTestControls>,
) -> Result<ComposedBifrost, BifrostBootError> {
    compose_bifrost_inner(inputs, test_controls).await
}

/// Shared implementation of [`compose_bifrost`] and
/// [`compose_bifrost_with_test_controls`].
async fn compose_bifrost_inner(
    inputs: BifrostBuildInputs,
    #[cfg(any(test, feature = "test-support"))] test_controls: Option<
        crate::state::BifrostTestControls,
    >,
) -> Result<ComposedBifrost, BifrostBootError> {
    let BifrostBuildInputs {
        target,
        deployment_profile,
        postgres,
        bifrost_storage,
        catalog: bifrost,
        resources: bifrost_resources,
        cluster: cluster_registry,
        token_verifier,
        peer_tls,
        config: bifrost_config,
        forge_config: forge_runtime,
        node_id,
        advertise_addr,
        data_root,
        shutdown,
        ingress_admission,
        ingress_budget_observer,
    } = inputs;
    let roles = BifrostRoles::for_target(target);
    if roles.contains(&BifrostRuntimeRole::Scribe) {
        bifrost_config
            .scribe
            .validate()
            .map_err(BifrostBootError::Scribe)?;
    }
    let postgres = Arc::new(postgres);
    let operator_pool =
        postgres
            .operator_pool()
            .ok_or_else(|| BifrostBootError::ForgeSchedulerRequired {
                detail: "platform-admin operator pool is unavailable".to_owned(),
            })?;
    let scribe_config = bifrost_config.scribe;
    let resource_plan = bifrost_resources.plan();
    for (resource, value) in [
        ("effective_cpu", resource_plan.effective_cpu as f64),
        (
            "memory_limit_bytes",
            resource_plan.memory_limit_bytes as f64,
        ),
        (
            "managed_memory_bytes",
            resource_plan.managed_memory_bytes as f64,
        ),
        (
            "scratch_limit_bytes",
            resource_plan.scratch_limit_bytes as f64,
        ),
    ] {
        metrics::gauge!(PROCESS_RESOURCE_PLAN, "resource" => resource).set(value);
    }
    let scribe_workers = resource_plan.scribe_workers;
    let pod_memory_limit = resource_plan.managed_memory_bytes;
    if roles.contains(&BifrostRuntimeRole::Scribe) {
        let scribe_resources = bifrost_resources.scribe().ok_or_else(|| {
            BifrostBootError::Scribe(
                "Scribe role selected without a composed Scribe capability".to_owned(),
            )
        })?;
        validate_scribe_expanded_request(
            scribe_config,
            scribe_resources.maximum_ingress_envelope_bytes(),
        )?;
    }
    let (staging_file_publisher, staging_file_inbox) = staging_file_channel(DEFAULT_HINT_CAPACITY)
        .map_err(|error| BifrostBootError::Scribe(error.to_string()))?;
    // Declared outside the Scribe block because the composed graph must never
    // reach the `Runtime` value: `ScribeBootParts` and the role structs carry a
    // `Handle` only, and this slot hands the executor straight to the single
    // `ScribeCoordinationRuntime` owner returned from this function. It is the
    // owner type from the start rather than a bare `Option<Runtime>` so that an
    // early error return from any later stage releases the executor through the
    // same non-blocking path, instead of running blocking `Runtime` drop glue on
    // this async frame.
    let mut coordination_runtime = ScribeCoordinationRuntime::new(None);
    // Same ownership rule as the coordination runtime above: declared here so an
    // early error from any later stage releases the executor without blocking.
    let mut compaction_runtime = ForgeCompactionRuntime::new(None);
    let scribe = if roles.contains(&BifrostRuntimeRole::Scribe) {
        let scribe_role = cluster_registry
            .reserve_scribe(
                &advertise_addr,
                ScribeCapabilitiesV1 {
                    tail_protocol_version: bifrost_oracle::scribe::tail_rpc::TAIL_PROTOCOL_VERSION,
                },
            )
            .await
            .map_err(|error| BifrostBootError::Scribe(error.to_string()))?;
        let stream = StreamIdentity::new(
            NodeId::new(node_id.as_uuid()),
            WriterEpoch::new(i64::try_from(scribe_role.fencing_token).map_err(|_| {
                BifrostBootError::Scribe("Scribe role fence exceeds the WAL epoch range".to_owned())
            })?),
        );
        let configured_geometry = scribe_config
            .scribe_geometry(
                resolve_forge_config(&forge_runtime)
                    .0
                    .default_target_file_size_bytes,
                u64::try_from(bifrost_resources.plan().managed_memory_bytes).unwrap_or(u64::MAX),
            )
            .map_err(|error| BifrostBootError::Scribe(error.to_string()))?;
        #[cfg(any(test, feature = "test-support"))]
        let geometry = test_controls
            .as_ref()
            .and_then(|controls| controls.scribe_geometry)
            .unwrap_or(configured_geometry);
        #[cfg(not(any(test, feature = "test-support")))]
        let geometry = configured_geometry;
        let wal_segment_bytes = geometry.wal_segment_bytes();
        let wal = Arc::new(
            WalWriter::new(
                data_root.wal(),
                *stream.node_id.as_bytes(),
                stream.writer_epoch.as_i64(),
                WalConfig::new(wal_segment_bytes)
                    .map_err(|error| BifrostBootError::Scribe(error.to_string()))?,
            )
            .map_err(|error| BifrostBootError::Scribe(error.to_string()))?,
        );
        // The dedicated coordination runtime hosts every long-lived Scribe
        // coordination task: the configured shard-owner lanes plus the
        // reconciliation and persistence loops. It is deliberately separate from
        // the request runtime so a saturated ingest path cannot starve shard
        // progress, and its thread count is the resource plan's resolved
        // coordination workers. Only the `Handle` is handed to
        // consumers; the `Runtime` value itself is moved into the single
        // non-`Clone` `ScribeCoordinationRuntime` owner returned below, which must
        // outlive Scribe role drain and releases the executor without blocking.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(scribe_workers.coordination_threads)
            .thread_name_fn(|| {
                static THREAD_INDEX: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                format!(
                    "wyrd-scribe-coordination-{}",
                    THREAD_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                )
            })
            .enable_all()
            .build()
            .map_err(|error| {
                BifrostBootError::Scribe(format!("coordination runtime failed: {error}"))
            })?;
        let coordination_handle = runtime.handle().clone();
        coordination_runtime = ScribeCoordinationRuntime::new(Some(runtime));
        #[cfg(any(test, feature = "test-support"))]
        let wal_sync_delay = test_controls
            .as_ref()
            .map_or(Duration::ZERO, |controls| controls.scribe_wal_sync_delay);
        let execution_pools = ScribeExecutionPools::new(
            ScribeIngressCpuPool::try_new_with_capacity(scribe_workers.ingress_cpu_threads, 256)
                .map_err(|error| {
                    BifrostBootError::Scribe(format!("ingress CPU pool failed: {error}"))
                })?,
            ScribePersistenceCpuPool::try_new_with_capacity(
                scribe_workers.persistence_cpu_threads,
                64,
            )
            .map_err(|error| {
                BifrostBootError::Scribe(format!("persistence CPU pool failed: {error}"))
            })?,
            ScribeWalIoPool::try_new_with_capacity_and_delay(
                scribe_config.wal_io_workers(),
                256,
                {
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        wal_sync_delay
                    }
                    #[cfg(not(any(test, feature = "test-support")))]
                    {
                        Duration::ZERO
                    }
                },
            )
            .map_err(|error| BifrostBootError::Scribe(format!("WAL IO pool failed: {error}")))?,
        );
        // Built once, not once per feature branch. The previous shape
        // duplicated every field under `test-support` and `not(test-support)`,
        // and a field added to only one of them compiles cleanly on the
        // all-features route while breaking the default-feature production
        // server. One initializer makes that divergence unrepresentable.
        // The freeze bound keeps two frozen hot-target keys waiting per
        // staging worker, so staging never idles for lack of work; a key past
        // its target beyond that stays writable until staging drains. It never
        // exceeds half the shared memory queries also use.
        let admission_defaults = AdmissionConfig {
            memory_limit_bytes: pod_memory_limit,
            immutable_limit_bytes: usize::try_from(geometry.staging_target_file_size_bytes())
                .unwrap_or(usize::MAX)
                .saturating_mul(2)
                .saturating_mul(scribe_workers.persistence_cpu_threads)
                .min(pod_memory_limit / 2),
        };
        #[cfg(any(test, feature = "test-support"))]
        let admission = test_controls
            .as_ref()
            .and_then(|controls| controls.scribe_admission)
            .unwrap_or(admission_defaults);
        #[cfg(not(any(test, feature = "test-support")))]
        let admission = admission_defaults;
        // One staging worker per persistence CPU thread: a worker spends most
        // of a job outside the CPU lane (fsyncs, the staged record, the
        // manifest, the shard's acknowledgement), so fewer workers than CPU
        // threads would leave the encode lane idle while generations wait.
        let persistence = ScribePersistenceConfig::new(
            Arc::new(postgres.vala().clone()),
            64,
            scribe_workers.persistence_cpu_threads,
        )
        .with_usage_emitter_required(true)
        .with_operator_pool(postgres.operator_pool().ok_or_else(|| {
            BifrostBootError::Scribe(
                "Scribe publication requires the platform operator pool".to_owned(),
            )
        })?);
        #[cfg(any(test, feature = "test-support"))]
        let persistence = persistence.with_test_faults(
            test_controls
                .as_ref()
                .map_or_else(Default::default, |controls| {
                    controls.scribe_persistence_faults.clone()
                }),
        );
        let scribe = Arc::new(ScribeImpl::new_with_execution_pools(ScribeBuildConfig {
            catalog: Some(Arc::clone(&bifrost)),
            operator: Arc::clone(bifrost_storage.objects()),
            wal,
            stream,
            admission,
            coordination_runtime: coordination_handle,
            execution_pools,
            persistence: Some(persistence),
            resources: bifrost_resources.scribe().ok_or_else(|| {
                BifrostBootError::Scribe(
                    "Scribe role selected without a composed Scribe capability".to_owned(),
                )
            })?,
            ingest_limits: scribe_config.ingest_limits(),
            geometry,
            staging_file_publisher: Some(staging_file_publisher),
        }));
        // A failed replay is role-local: faulting the WAL leaves Scribe
        // unready, its fence reserved but never activated, and its WAL and
        // staged files untouched for operator repair, while the other roles
        // keep serving.
        let replayed = match scribe.replay_wal_async().await {
            Ok(_) => true,
            Err(error) => {
                tracing::error!(
                    %error,
                    "Scribe WAL recovery failed; Scribe stays unready for operator repair"
                );
                scribe.wal_fault().cancel();
                false
            }
        };
        if let Err(error) = scribe.tail_service() {
            if let Err(cleanup_error) = cluster_registry.shutdown_role(scribe_role.clone()).await {
                tracing::warn!(%cleanup_error, "failed to release reserved Scribe fence after tail failure");
            }
            return Err(BifrostBootError::Scribe(format!(
                "tail service failed before role activation: {error}"
            )));
        }
        // A peer-mode Scribe stays reserved but unready until its private
        // listener serves; the serving owner activates it then.
        if replayed && peer_tls.is_none() {
            if let Err(error) = cluster_registry.activate(&scribe_role).await {
                if let Err(cleanup_error) =
                    cluster_registry.shutdown_role(scribe_role.clone()).await
                {
                    tracing::warn!(%cleanup_error, "failed to release reserved Scribe fence after activation failure");
                }
                return Err(BifrostBootError::Scribe(error.to_string()));
            }
            if let Err(error) = cluster_registry.refresh_snapshot().await {
                if let Err(cleanup_error) =
                    cluster_registry.shutdown_role(scribe_role.clone()).await
                {
                    tracing::warn!(%cleanup_error, "failed to release active Scribe fence after snapshot failure");
                }
                return Err(BifrostBootError::Scribe(error.to_string()));
            }
        }
        Some(ScribeBootParts {
            scribe,
            scribe_role,
        })
    } else {
        None
    };

    let forge = if roles.contains(&BifrostRuntimeRole::ForgeCoordinator)
        || roles.contains(&BifrostRuntimeRole::ForgeWorker)
    {
        let (mut forge_config, maintenance_interval) = resolve_forge_config(&forge_runtime);
        forge_config.max_plan_parallelism =
            ForgeConfig::default_max_plan_parallelism(resource_plan.effective_cpu);
        #[cfg(any(test, feature = "test-support"))]
        let forge_config = test_controls
            .as_ref()
            .and_then(|controls| controls.forge_config.clone())
            .unwrap_or(forge_config);
        // Query history expires physically after the window its reads honour.
        let forge_config = ForgeConfig {
            query_profile_horizon: wyrd_spec::vala::expiration::ExpirationHorizon::days(
                bifrost_config.oracle.query_profile_retention_days,
            ),
            ..forge_config
        };
        #[cfg(any(test, feature = "test-support"))]
        let object_store: Arc<dyn ForgeObjectStore> = test_controls
            .as_ref()
            .and_then(|controls| controls.forge_object_store.clone())
            .unwrap_or_else(|| Arc::new(ForgeObjects::new(&bifrost_storage)));
        #[cfg(not(any(test, feature = "test-support")))]
        let object_store: Arc<dyn ForgeObjectStore> = Arc::new(ForgeObjects::new(&bifrost_storage));
        let coordinator = ForgeCoordinator::new(ForgeBuildConfig {
            resources: bifrost_resources.forge().ok_or_else(|| {
                BifrostBootError::ForgeSchedulerRequired {
                    detail: "Forge role selected without a composed Forge capability".to_owned(),
                }
            })?,
            spill_root: data_root.forge_spill().to_path_buf(),
            vala: postgres.vala().clone(),
            operator_pool: operator_pool.clone(),
            catalog: {
                #[cfg(any(test, feature = "test-support"))]
                {
                    test_controls
                        .as_ref()
                        .and_then(|controls| controls.forge_catalog.clone())
                        .unwrap_or_else(|| bifrost.iceberg_catalog())
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    bifrost.iceberg_catalog()
                }
            },
            warehouse: bifrost_oracle::catalog::warehouse_uri(bifrost_storage.backend()),
            object_store,
            hints: staging_file_inbox,
            config: forge_config,
            maintenance_interval,
            scheduler_owner: node_id.as_uuid(),
            clock: {
                #[cfg(any(test, feature = "test-support"))]
                {
                    test_controls
                        .as_ref()
                        .map_or_else(ForgeClock::system, |controls| controls.forge_clock.clone())
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    ForgeClock::system()
                }
            },
            #[cfg(any(test, feature = "test-support"))]
            completion_observer: test_controls
                .as_ref()
                .and_then(|controls| controls.forge_completion_observer.clone()),
            #[cfg(any(test, feature = "test-support"))]
            scheduler_trigger: test_controls
                .as_ref()
                .map(|controls| controls.forge_scheduler_trigger.clone()),
            telemetry: Arc::new(ForgeTelemetry::new()),
        })?;
        // A peer-mode coordinator publishes its private listener with every
        // leader term, so commit notices from other replicas reach the leader.
        // A dedicated Forge worker holds dial-only credentials: it never
        // contends for a term, so its local advertise marker is never
        // published, and the same route carries its pulls and reports.
        let coordinator = Arc::new(match &peer_tls {
            Some(tls) => coordinator
                .with_leader_peer(ForgeLeaderPeer::new(advertise_addr.clone(), tls.clone())),
            None => coordinator,
        });
        // Only the Forge worker role runs admitted compaction plans, so only it
        // builds the dedicated executor. Its thread count is the resolved
        // effective CPU the same plan derived the memory budget from, rather
        // than a second CPU knob that could disagree with it.
        let worker = if roles.contains(&BifrostRuntimeRole::ForgeWorker) {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(resource_plan.effective_cpu)
                .thread_name_fn(|| {
                    static THREAD_INDEX: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    format!(
                        "wyrd-forge-compaction-{}",
                        THREAD_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    )
                })
                .enable_all()
                .build()
                .map_err(|error| {
                    BifrostBootError::Forge(ForgeError::InvalidConfig {
                        detail: format!("Forge compaction runtime failed: {error}"),
                    })
                })?;
            compaction_runtime = ForgeCompactionRuntime::new(Some(runtime));
            let handle = compaction_runtime
                .handle()
                .expect("the owner was just constructed around a live runtime");
            Some(Arc::new(
                ForgeWorker::new(
                    Arc::clone(&coordinator),
                    forge_compaction_worker_config(&resource_plan, &forge_runtime),
                    node_id.as_uuid(),
                )
                .map_err(BifrostBootError::Forge)?
                .on_compaction_runtime(handle),
            ))
        } else {
            None
        };
        Some(Arc::new(Forge::new(
            roles
                .contains(&BifrostRuntimeRole::ForgeCoordinator)
                .then_some(coordinator),
            worker,
            shutdown.clone(),
            node_id,
        )))
    } else {
        None
    };

    // The one process membership poller: every role, the forwarder, and the
    // Scribe outbox read this registry, and it outlives their drain.
    let membership_poller = Arc::clone(&cluster_registry).start_snapshot_poller();
    // The one process Card registry reader: Gate describes public frames and
    // the outbox its trusted frames through the same descriptor cache.
    let cards = bifrost_oracle::gate::attribution::CardRegistry::new(postgres.wyrd().clone());
    // The one process Scribe outbox: Gate, Oracle, peer security, every
    // request-path decision, gateway capture, and Verifier results stage on
    // it. It submits to the local Scribe, else to a peer Scribe, in frames
    // that fit the configured Scribe request ceiling, and charges what it
    // holds to the process memory ledger.
    let scribe_outbox = ScribeSink::bounded_outbox(
        ScribeRoute::select(
            scribe.as_ref().map(|parts| &parts.scribe),
            &cluster_registry,
            peer_tls.as_ref(),
            Some(cards.clone()),
        ),
        scribe_config.ingest_request_bytes,
        wyrd_runtime::outbox::OutboxLimits {
            items: scribe_config.outbox_capacity,
            bytes: scribe_config.outbox_bytes,
        },
        Some(postgres.wyrd().clone()),
        Some(bifrost_resources.process().memory()),
    );
    // Every confirmed Bifrost object effect is recorded on the outbox from
    // here on, before any role writes; standalone storage binds when the
    // application state is assembled. A composition that fails after this
    // releases the binding, as shutdown does, so the outbox's sink does not
    // keep the storage owner alive.
    let recorder = bifrost_storage.recorder().clone();
    recorder.bind(Arc::new(Arc::clone(&scribe_outbox)));
    let composed = async {
        let scribe = if let Some(parts) = scribe {
            parts
                .scribe
                .set_usage_emitter(Arc::new(ScribeUsageEmitter::new(Arc::clone(
                    &scribe_outbox,
                ))));
            parts.scribe.set_ingress_observer(ingress_budget_observer);
            let fragment_security_audit = Arc::new(
                PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&scribe_outbox))
                    .await
                    .map_err(|error| BifrostBootError::Scribe(error.to_string()))?,
            );
            let fragment_authority =
                Arc::new(OraclePeerAuthority::new(fragment_security_audit.clone()));
            Some(Arc::new(Scribe::new(ScribeBuildInputs {
                ingest: parts.scribe,
                catalog: Arc::clone(&bifrost),
                resources: bifrost_resources.scribe().ok_or_else(|| {
                    BifrostBootError::Scribe(
                        "selected Scribe role has no root-derived resource capability".to_owned(),
                    )
                })?,
                cluster: Arc::clone(&cluster_registry),
                registered_role: parts.scribe_role,
                fragment_verifier: fragment_authority,
                fragment_security_audit,
                max_query_deadline: bifrost_config.oracle.max_query_deadline(),
                process_drain: shutdown.clone(),
                activated: peer_tls.is_none(),
            })))
        } else {
            None
        };
        let oracle = OracleRoleBuilder {
            postgres: Arc::clone(&postgres),
            catalog: Arc::clone(&bifrost),
            resources: bifrost_resources.clone(),
            config: &bifrost_config,
            target,
            deployment_profile,
            cluster: Arc::clone(&cluster_registry),
            node_id,
            advertise_addr: &advertise_addr,
            peer_tls: peer_tls.clone(),
            local_scribe: scribe.clone(),
            audit: Arc::clone(&scribe_outbox),
            shutdown: shutdown.clone(),
        }
        .build()
        .await?;
        let forwarding_audit = Arc::new(
            PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&scribe_outbox))
                .await
                .map_err(|error| BifrostBootError::OraclePeer(error.to_string()))?,
        );
        let forwarding_authority = Arc::new(OraclePeerAuthority::new(forwarding_audit));
        let query_controls = oracle.as_ref().map_or_else(
            || {
                RunningQueryControls::new(
                    None,
                    Arc::new(OracleLifecycleTransport::new(
                        Arc::clone(&cluster_registry),
                        node_id,
                        peer_tls.clone(),
                    )),
                    Arc::clone(&cluster_registry),
                )
            },
            |runtime| runtime.query_controls().clone(),
        );
        let query_forwarder = Arc::new(ReadyOracleForwarder::new(ReadyOracleForwarderInputs {
            cluster: Arc::clone(&cluster_registry),
            local_oracle: oracle.as_ref().map(|runtime| Arc::clone(runtime.engine())),
            local_node_id: node_id,
            local_fence: oracle
                .as_ref()
                .map(|runtime| runtime.registered_role().fencing_token),
            tls: peer_tls,
            authority: forwarding_authority,
            config: OracleConfig {
                default_deadline: bifrost_config.oracle.default_query_deadline(),
                max_deadline: bifrost_config.oracle.max_query_deadline(),
                ..OracleConfig::default()
            },
            workloads: bifrost_resources.process().workloads().clone(),
        }));
        let interceptor =
            bifrost_oracle::gate::auth::ingest_auth_interceptor(Arc::clone(&token_verifier));
        let ingest_limits = scribe_config.ingest_limits();
        let gate = match scribe.as_ref() {
            Some(runtime) => bifrost_oracle::gate::Gate::with_scribe(
                Arc::clone(runtime.ingest()),
                interceptor,
                ingest_limits,
            ),
            None => bifrost_oracle::gate::Gate::without_scribe(interceptor, ingest_limits),
        }
        .with_query_dispatch(
            Arc::clone(&query_forwarder) as Arc<dyn bifrost_oracle::oracle::OracleQueryDispatch>
        )
        .with_audit(Arc::clone(&scribe_outbox))
        .with_card_registry(cards)
        .with_ingress_admission(ingress_admission);
        let bulk_ingest = Arc::new(bifrost_oracle::bulk::BulkIngest::new(
            Arc::clone(&bifrost),
            bifrost_resources.bulk_memory_pool(),
            Arc::clone(&scribe_outbox) as Arc<dyn bifrost_oracle::gate::GateAudit>,
            bifrost_oracle::bulk::BulkIngestConfig::default(),
        ));
        Ok::<_, BifrostBootError>(ComposedBifrost {
            bifrost: Bifrost::assembled(BifrostComposition {
                gate,
                scribe,
                forge,
                oracle,
                bulk_ingest: Some(bulk_ingest),
                bifrost_storage,
                transport: bifrost_resources.transport_admission(),
                token_verifier,
                query_forwarder: Some(query_forwarder),
                query_controls: Some(query_controls),
                scribe_outbox,
                membership_poller,
                #[cfg(any(test, feature = "test-support"))]
                resources: Some(bifrost_resources.clone()),
            }),
            coordination_runtime,
            compaction_runtime,
            data_root,
        })
    }
    .await;
    if composed.is_err() {
        recorder.release();
    }
    composed
}

/// Derives one Forge worker's local compaction-admission bounds.
///
/// Every bound comes from values the immutable [`ResourcePlan`] already
/// resolved, so a node cannot admit compaction work its own resource plan did
/// not reserve. Memory is not bounded here: each rewrite charges the shared
/// governor through its own pool. Running parallelism is one unit per
/// effective CPU (`effective_cpu.max(1)`), and waiting parallelism is roomy
/// (`(effective_cpu × 16).max(64)`) so all `BinPack` plans of a compaction
/// attempt fit in the pending queue without rejection while earlier plans run
/// within the pod's CPU and memory budget. Tenant fairness is unrelated to
/// either and stays with the SQL fair claim.
pub fn forge_compaction_worker_config(
    plan: &ResourcePlan,
    forge_runtime: &ForgeRuntimeConfig,
) -> ForgeWorkerConfig {
    let max_task_parallelism = u32::try_from(plan.effective_cpu).unwrap_or(u32::MAX).max(1);
    let pending_task_parallelism = u32::try_from(plan.effective_cpu.saturating_mul(16).max(64))
        .unwrap_or(u32::MAX)
        .max(max_task_parallelism);
    ForgeWorkerConfig {
        per_tenant_active_cap: forge_runtime.resolved_per_tenant_active_cap(),
        max_task_parallelism,
        pending_task_parallelism,
        ..ForgeWorkerConfig::default()
    }
}

/// The exact system sentinel and signing authority are checked before the
/// Oracle role advertises readiness. Development and production use the exact
/// same signing authority already selected for the server auth surface.
///
/// # Errors
///
/// Returns [`BifrostBootError::OraclePeer`] when the sentinel, signing key,
/// memory owner, Redux storage adapter, role registration, or snapshot refresh
/// is unavailable. No peer service is attached on partial construction.
/// Owns Oracle construction, activation, publication, and rollback for one boot.
///
/// All dependencies are retained by this owner until activation succeeds, so
/// every partial failure follows the same fenced-role cleanup path.
struct OracleRoleBuilder<'a> {
    /// Shared production PostgreSQL handles.
    postgres: Arc<ServerPostgres>,
    /// Shared Bifrost catalog used by persisted providers.
    catalog: Arc<BifrostCatalog>,
    /// Root-derived selected-role resource graph.
    resources: BifrostRoleResources,
    /// Validated Bifrost configuration borrowed for this activation.
    config: &'a BifrostRuntimeConfig,
    /// Closed process target controlling Oracle selection.
    target: ServerTarget,
    /// Deployment posture used for remote TLS validation.
    deployment_profile: DeploymentProfile,
    /// Cluster registry owning the role fence and readiness publication.
    cluster: Arc<ClusterRegistry>,
    /// Stable node identity advertised to peer services.
    node_id: ClusterNodeId,
    /// Bound endpoint published in cluster membership.
    advertise_addr: &'a str,
    /// Cluster mTLS identity; present only in peer mode, where it is the sole
    /// trust boundary for every private call this Oracle sends or receives.
    peer_tls: Option<BifrostPeerTls>,
    /// Co-located Scribe a process-local Oracle lists and reads in-process.
    local_scribe: Option<Arc<Scribe>>,
    /// Process Scribe outbox for the leader's read decisions and tenant refusals.
    audit: Arc<ScribeOutbox>,
    /// One process-wide shutdown token injected into every Oracle owner.
    shutdown: CancellationToken,
}

impl OracleRoleBuilder<'_> {
    /// Constructs the combined fenced API-serving follower without publishing a partial peer.
    ///
    /// # Errors
    ///
    /// Returns a server boot error when the configured closed role set cannot
    /// be constructed, fenced, reconciled, activated, and published.
    async fn build(self) -> Result<Option<Arc<Oracle>>, BifrostBootError> {
        if !BifrostRoles::for_target(self.target).contains(&BifrostRuntimeRole::Oracle) {
            return Ok(None);
        }
        // A peer-mode Oracle stays reserved but unready until its private
        // listener serves; the serving owner activates it then.
        let activate = self.peer_tls.is_none();
        let built = self.construct().await?;
        built
            .start_reconcile_activate_publish(activate)
            .await
            .map(Some)
    }

    /// Constructs one Oracle role and retains its reserved fence.
    ///
    /// # Errors
    /// Returns [`BifrostBootError::OraclePeer`] when security, dependency, or
    /// durable-role construction fails.
    async fn construct(self) -> Result<BuiltOracleRole, BifrostBootError> {
        let Self {
            postgres,
            catalog,
            resources: roles,
            config,
            target: _,
            deployment_profile,
            cluster,
            node_id,
            advertise_addr,
            peer_tls,
            local_scribe,
            audit,
            shutdown,
        } = self;
        // The same immutable identity serves Scribe-tail discovery and the
        // Analytical east-west plane; naming it twice would let the two drift.
        let tail_tls = peer_tls.clone();
        let security_audit = Arc::new(
            PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&audit))
                .await
                .map_err(|error| BifrostBootError::OraclePeer(error.to_string()))?,
        );
        let authority = Arc::new(OraclePeerAuthority::new(security_audit.clone()));
        let resource_plan = roles.plan();
        let resources = roles.oracle().ok_or_else(|| {
            BifrostBootError::OraclePeer(
                "Oracle role selected without a composed Oracle capability".to_owned(),
            )
        })?;
        let configured_cpu = resource_plan.effective_cpu as f64;
        let memory_bytes_per_slot = u64::try_from(
            bifrost_oracle::resources::ORACLE_PARTITION_MEMORY_BYTES,
        )
        .map_err(|_| BifrostBootError::OraclePeer("worker quantum exceeds u64".to_owned()))?;
        // Derive Oracle capability sizing from the portable resource plan.
        let memory_budget_bytes = u64::try_from(resource_plan.managed_memory_bytes)
            .map_err(|_| BifrostBootError::OraclePeer("memory budget exceeds u64".to_owned()))?;
        let raw_slots = u32::try_from(
            bifrost_oracle::resources::oracle_worker_slots(resource_plan)
                .map_err(|error| BifrostBootError::OraclePeer(error.to_string()))?,
        )
        .map_err(|_| BifrostBootError::OraclePeer("Oracle slot count exceeds u32".to_owned()))?;
        let calibrated = load_oracle_admission_translation(&config.oracle, raw_slots)
            .map_err(BifrostBootError::OraclePeer)?;
        // Without an approved calibration profile the split is derived from the
        // same raw units the capability advertises, so a pod's local capacity is
        // never a number an operator has to reconcile by hand.
        let default_split = OracleClassSplit::derive(raw_slots);
        let oracle_config = OracleConfig {
            max_workers_per_query: config.oracle.max_workers_per_query,
            file_scan_bytes_per_task: config.oracle.file_scan_bytes_per_task,
            attempt_memory_bytes: config.oracle.max_frame_bytes.min(8 * 1024 * 1024),
            interactive_slots: calibrated
                .as_ref()
                .map_or(default_split.interactive_floor_units, |value| {
                    value.interactive_slots
                }),
            analytical_slots: calibrated
                .as_ref()
                .map_or(default_split.analytical_max_units, |value| {
                    value.analytical_slots
                }),
            tenant_interactive_slots: calibrated
                .as_ref()
                .map_or(default_split.total_units(), |value| {
                    value.tenant_interactive_slots
                }),
            tenant_analytical_slots: calibrated
                .as_ref()
                .map_or(default_split.analytical_max_units, |value| {
                    value.tenant_analytical_slots
                }),
            queue_capacity: calibrated.as_ref().map_or(
                u32::try_from(config.oracle.admission_waiters).map_err(|_| {
                    BifrostBootError::OraclePeer("Oracle queue capacity exceeds u32".to_owned())
                })?,
                |value| value.queue_capacity,
            ),
            max_queue_wait: calibrated.as_ref().map_or(
                Duration::from_millis(config.oracle.max_queue_wait_ms),
                |value| value.max_queue_wait,
            ),
            default_deadline: config.oracle.default_query_deadline(),
            max_deadline: config.oracle.max_query_deadline(),
            ..OracleConfig::default()
        };
        let capabilities = OracleCapabilitiesV1 {
            storage_protocol_version: 1,
            cpu_cores: configured_cpu,
            memory_budget_bytes,
            cpu_cores_per_slot: 1.0,
            memory_bytes_per_slot,
            raw_slots,
            usable_slots: raw_slots,
            supported_classes: oracle_supported_classes(oracle_config.analytical_slots),
            max_workers_per_query: u32::try_from(config.oracle.max_workers_per_query).map_err(
                |_| BifrostBootError::OraclePeer("worker fanout exceeds u32".to_owned()),
            )?,
        };
        // Publish the resolved split on the shared process root before any
        // query or follower can charge it, so leader admission and follower
        // acquisition enforce one local capacity rather than two derivations.
        let split = resources.install_class_split(OracleClassSplit {
            interactive_floor_units: oracle_config.interactive_slots,
            analytical_max_units: oracle_config.analytical_slots,
        });
        let running_slots = usize::try_from(split.total_units()).map_err(|_| {
            BifrostBootError::OraclePeer("Oracle slot count exceeds usize".to_owned())
        })?;
        // Query concurrency is the single number that decides whether this node
        // serves or queues, and it is derived rather than configured. An
        // operator diagnosing query latency needs it at startup, not inferred
        // from a saturation warning under load.
        tracing::info!(
            running_slots,
            interactive_floor_units = split.interactive_floor_units,
            analytical_max_units = split.analytical_max_units,
            configured = resource_plan.oracle_query_slot_limit.is_some(),
            admission_waiters = config.oracle.admission_waiters,
            effective_cpu = resource_plan.effective_cpu,
            managed_memory_bytes = resource_plan.managed_memory_bytes,
            "Oracle admission capacity resolved"
        );
        let reservations = Arc::new(ReservationRegistry::new(running_slots, 1_024));
        let snapshot = cluster.snapshot();
        validate_remote_oracle_addresses(
            deployment_profile,
            snapshot
                .live_oracles()
                .into_iter()
                .filter(|lease| lease.key.node_id != node_id)
                .map(|lease| lease.address.as_str()),
        )?;
        // Remote Oracle peers exist only in peer mode, which always carries
        // the cluster mTLS identity; the local `all` target dispatches in-process.
        let remote_transport = tail_tls.clone().map(|tls| {
            Arc::new(TonicOraclePeerTransport::with_tls(
                Arc::clone(&cluster),
                tls,
            ))
        });
        let lifecycle_transport = Arc::new(OracleLifecycleTransport::new(
            Arc::clone(&cluster),
            node_id,
            tail_tls.clone(),
        ));
        let tail_discovery = Arc::new(RegistryTailStreamDiscovery::new(
            tail_tls,
            local_scribe.as_ref().map(|scribe| scribe.tail_admission()),
        ));
        let stage_authority: Arc<dyn bifrost_oracle::oracle::peer::OracleStageAuthority> =
            authority.clone();
        let role = cluster
            .reserve_oracle(advertise_addr, capabilities)
            .await
            .map_err(|error| BifrostBootError::OraclePeer(error.to_string()))?;
        let oracle_resources = roles.oracle().ok_or_else(|| {
            BifrostBootError::OraclePeer(
                "Oracle peer role requires root resource capability".to_owned(),
            )
        })?;
        let worker = Arc::new(OraclePeerWorker::new(
            Arc::clone(&reservations),
            oracle_resources.clone(),
        ));
        let peer = Arc::new(OraclePeerRuntime::new(
            Arc::clone(&worker),
            Arc::clone(&security_audit),
            lifecycle_transport,
            Arc::clone(&authority),
        ));
        let peer_transports = Arc::new(OraclePeerTransportDirectory::new(
            node_id,
            remote_transport,
            local_scribe.map(|scribe| {
                Arc::new(ScribeFragmentExecutor::new(scribe))
                    as Arc<dyn bifrost_oracle::oracle::dispatcher::OraclePeerTransport>
            }),
        ));
        let oracle = match OracleEngine::new(OracleBuildConfig {
            shutdown: shutdown.clone(),
            catalog: Arc::clone(&catalog),
            vala: postgres.vala().clone(),
            cluster: Arc::clone(&cluster),
            local_role: role.clone(),
            memory: OracleMemoryResources { resources },
            profiles: query_profile_recorder(Arc::clone(&audit)),
            audit,
            reservations,
            stage_authority: Some(stage_authority),
            peer_tls,
            tail_discovery: Some(tail_discovery),
            peer_transports: Some(peer_transports),
            config: oracle_config,
        }) {
            Ok(oracle) => Arc::new(oracle),
            Err(error) => {
                release_failed_oracle_role(&cluster, &role, "construction").await;
                return Err(BifrostBootError::OraclePeer(error.to_string()));
            }
        };
        Ok(BuiltOracleRole {
            catalog,
            oracle,
            role,
            peer,
            cluster,
            resources: oracle_resources,
            shutdown,
        })
    }
}

/// Rejects plaintext live remote Oracle membership before runtime publication.
///
/// # Errors
/// Returns [`BifrostBootError::OraclePeer`] when production membership contains
/// any remote address without the `https://` scheme.
fn validate_remote_oracle_addresses<'a>(
    profile: DeploymentProfile,
    addresses: impl Iterator<Item = &'a str>,
) -> Result<(), BifrostBootError> {
    if profile.is_production()
        && let Some(address) = addresses
            .into_iter()
            .find(|address| !address.starts_with("https://"))
    {
        return Err(BifrostBootError::OraclePeer(format!(
            "live remote Oracle membership address must use https://: {address}"
        )));
    }
    Ok(())
}

/// Fully constructed Oracle role waiting for lifecycle publication.
struct BuiltOracleRole {
    /// Shared catalog retained by the selected Oracle owner.
    catalog: Arc<BifrostCatalog>,
    /// Oracle engine awaiting startup reconciliation.
    oracle: Arc<OracleEngine>,
    /// Reserved cluster role fence.
    role: RegisteredRole,
    /// Oracle-owned private peer service attached after role activation.
    peer: Arc<OraclePeerRuntime>,
    /// Cluster owner used for activation and snapshot publication.
    cluster: Arc<ClusterRegistry>,
    /// Root-derived Oracle resource capability.
    resources: bifrost_oracle::resources::OracleResources,
    /// One process-wide shutdown token retained through lifecycle publication.
    shutdown: CancellationToken,
}

impl BuiltOracleRole {
    /// Starts reconciliation, optionally activates the role, and publishes query access.
    ///
    /// With `activate` false the fence stays reserved but unready, so no peer
    /// routes to this Oracle before its private listener serves; the serving
    /// owner then calls [`Oracle::activate`]. One-process deployments with no
    /// private listener activate here.
    ///
    /// # Errors
    /// Returns [`BifrostBootError::OraclePeer`] when startup reconciliation,
    /// activation, snapshot refresh, or readiness publication fails.
    async fn start_reconcile_activate_publish(
        self,
        activate: bool,
    ) -> Result<Arc<Oracle>, BifrostBootError> {
        let Self {
            catalog,
            oracle,
            role,
            peer,
            cluster,
            resources,
            shutdown,
        } = self;
        match tokio::time::timeout(ORACLE_STARTUP_TIMEOUT, oracle.await_startup()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "startup reconciliation").await;
                return Err(BifrostBootError::OraclePeer(error.to_string()));
            }
            Err(_) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "startup reconciliation").await;
                return Err(BifrostBootError::OraclePeer(
                    "Oracle startup admission reconciliation timed out".to_owned(),
                ));
            }
        }
        if activate {
            if let Err(error) = cluster.activate(&role).await {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "activation").await;
                return Err(BifrostBootError::OraclePeer(error.to_string()));
            }
            if let Err(error) = cluster.refresh_snapshot().await {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "snapshot refresh").await;
                return Err(BifrostBootError::OraclePeer(error.to_string()));
            }
            oracle.refresh_membership(&cluster.snapshot());
            if !oracle.is_ready() {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "readiness publication").await;
                return Err(BifrostBootError::OraclePeer(
                    "Oracle role did not become ready after activation".to_owned(),
                ));
            }
        }
        let lifecycle_transport = peer.lifecycle_transport();
        let query_runtime = match Oracle::new(OracleBuildInputs {
            engine: Arc::clone(&oracle),
            catalog,
            registered_role: role.clone(),
            cluster: Arc::clone(&cluster),
            lifecycle_transport,
            resources,
            peer,
            process_drain: shutdown,
            activated: activate,
        }) {
            Ok(runtime) => Arc::new(runtime),
            Err(error) => {
                oracle.shutdown(std::time::Instant::now()).await;
                release_failed_oracle_role(&cluster, &role, "lifecycle construction").await;
                return Err(BifrostBootError::OraclePeer(error.to_string()));
            }
        };
        Ok(query_runtime)
    }
}

/// Releases a reserved or active Oracle fence after partial boot failure.
async fn release_failed_oracle_role(
    cluster: &ClusterRegistry,
    role: &RegisteredRole,
    phase: &'static str,
) {
    if let Err(error) = cluster.shutdown_role(role.clone()).await {
        tracing::warn!(%error, phase, "failed to release Oracle fence after boot failure");
    }
}

/// Seed `[[trusted_issuers]]` and `[[workload_bindings]]` into Postgres under
/// Returns the query classes this pod's own local split can actually admit.
///
/// Interactive is always served. Analytical is advertised only when the local
/// split reserves at least one Analytical slot, because a leader that
/// deterministically selects a replica advertising a class it always refuses
/// would fail a query a capable replica could have served.
fn oracle_supported_classes(analytical_slots: u32) -> Vec<QueryClass> {
    if analytical_slots > 0 {
        vec![QueryClass::Interactive, QueryClass::Analytical]
    } else {
        vec![QueryClass::Interactive]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A pod advertises Analytical only when its own split can admit one.
    ///
    /// # Panics
    ///
    /// Panics when a disabled split still advertises the class.
    #[test]
    fn oracle_advertises_only_locally_admissible_classes() {
        assert_eq!(
            oracle_supported_classes(0),
            vec![QueryClass::Interactive],
            "a split that disables Analytical must not advertise it"
        );
        assert_eq!(
            oracle_supported_classes(1),
            vec![QueryClass::Interactive, QueryClass::Analytical]
        );
    }

    /// The compaction runtime is role-scoped and sized from effective CPU.
    ///
    /// Only a process that actually runs admitted plans builds a dedicated
    /// executor, and its admission bounds follow the resolved effective CPU
    /// rather than a second knob that could disagree. Memory is not bounded
    /// here: every rewrite charges the one shared governor.
    ///
    /// # Panics
    ///
    /// Panics when a non-worker role builds an executor or the derived
    /// admission bounds do not follow effective CPU.
    #[test]
    fn forge_runtime_is_role_scoped_and_cpu_sized() {
        let mut plan = ResourcePlan {
            memory_limit_bytes: 4 * 1024 * 1024 * 1024,
            effective_cpu: 6,
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes:
                bifrost_oracle::resources::partitioning::ORACLE_PARTITION_SCAN_BYTES,
            server_memory_min_bytes: 1024 * 1024 * 1024,
            managed_memory_bytes: 3 * 1024 * 1024 * 1024,
            scribe_enabled: false,
            oracle_enabled: false,
            forge_enabled: true,
            scratch_limit_bytes: 1024 * 1024 * 1024,
            scribe_workers: bifrost_oracle::resources::ScribeWorkers::resolve(
                6,
                bifrost_oracle::resources::ScribeWorkerOverrides::default(),
            ),
        };
        let forge_runtime = ForgeRuntimeConfig::default();
        let worker = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(
            worker.max_task_parallelism, 6,
            "one parallelism unit per effective CPU"
        );
        assert_eq!(
            worker.pending_task_parallelism, 96,
            "pending queue holds (effective_cpu * 16).max(64)"
        );
        assert_eq!(worker.per_tenant_active_cap, 1);
        worker
            .validate()
            .expect("composition-derived bounds are usable");
        assert_eq!(
            ForgeConfig::default_max_plan_parallelism(plan.effective_cpu),
            plan.effective_cpu.clamp(1, 16),
            "per-plan parallelism allocates effective CPU clamped to 1..=16"
        );
        assert_eq!(ForgeConfig::default_max_plan_parallelism(1), 1);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(2), 2);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(4), 4);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(16), 16);
        assert_eq!(ForgeConfig::default_max_plan_parallelism(64), 16);
        plan.effective_cpu = 16;
        let worker_16 = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(worker_16.max_task_parallelism, 16);
        assert_eq!(worker_16.pending_task_parallelism, 256);
        plan.effective_cpu = 0;
        assert_eq!(
            ForgeConfig::default_max_plan_parallelism(plan.effective_cpu),
            1,
            "per-plan parallelism never falls below one"
        );
        let worker_zero = super::forge_compaction_worker_config(&plan, &forge_runtime);
        assert_eq!(worker_zero.max_task_parallelism, 1);
        assert_eq!(worker_zero.pending_task_parallelism, 64);
        worker_zero
            .validate()
            .expect("running parallelism never falls below one");

        // Only the Forge worker role reaches the executor construction at all.
        let production = include_str!("compose.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("boot module has production source before tests");
        assert_eq!(
            production
                .matches("compaction_runtime = ForgeCompactionRuntime::new(Some(runtime))")
                .count(),
            1,
            "exactly one composition site installs the dedicated executor"
        );
        let installed = production
            .split("compaction_runtime = ForgeCompactionRuntime::new(Some(runtime))")
            .next()
            .expect("source before the install site");
        assert!(
            installed
                .rsplit("if roles.contains(")
                .next()
                .is_some_and(|guard| guard.starts_with("&BifrostRuntimeRole::ForgeWorker)")),
            "the executor must be built only under the Forge worker role guard"
        );
    }

    /// Boot rejects an expanded request above the cap while accepting its exact boundary.
    ///
    /// # Panics
    ///
    /// Panics if a cap one byte too small is accepted or the exact cap is refused.
    #[test]
    fn scribe_boot_rejects_expanded_request_above_cap() {
        let config = ScribeRuntimeConfig::default();
        let required = config.ingest_limits().expanded_bytes();
        let error = validate_scribe_expanded_request(config, required - 1)
            .expect_err("an expanded request above the cap must fail boot");
        assert!(error.to_string().contains("configured expanded request"));
        validate_scribe_expanded_request(config, required)
            .expect("an expanded request equal to the cap must remain bootable");
    }

    /// An empty `forge` config resolves to the compiled `ForgeConfig` default
    /// and the default maintenance interval, pinning byte-identical no-config
    /// behavior (AC1).
    ///
    /// # Panics
    ///
    /// Panics when the resolved config or interval differs from the compiled
    /// defaults, including the 2 GiB deployment file target.
    #[test]
    fn resolve_forge_config_defaults_match_compiled_defaults() {
        let (config, maintenance_interval) = resolve_forge_config(&ForgeRuntimeConfig::default());
        assert_eq!(config, ForgeConfig::default());
        assert_eq!(
            config.default_target_file_size_bytes,
            2 * 1024 * 1024 * 1024,
            "an unset deployment file target is 2 GiB, not Iceberg's 512 MiB"
        );
        assert_eq!(maintenance_interval, DEFAULT_MAINTENANCE_INTERVAL);
    }

    /// Supplied `forge` values override the compiled defaults on exactly the
    /// promoted fields, and the resolved config still validates fail-closed.
    ///
    /// # Panics
    ///
    /// Panics when a supplied value is not carried into the resolved config or
    /// when the overridden config fails validation.
    #[test]
    fn resolve_forge_config_applies_supplied_overrides() {
        let runtime = ForgeRuntimeConfig {
            orphan_gc_ttl_secs: Some(3_600),
            snapshot_retention_secs: Some(43_200),
            orphan_gc_max_list_pages: Some(64),
            orphan_gc_run_budget_secs: Some(30),
            maintenance_interval_secs: Some(45),
            target_file_size_bytes: Some(4_294_967_296),
            ..ForgeRuntimeConfig::default()
        };
        let (config, maintenance_interval) = resolve_forge_config(&runtime);
        assert_eq!(config.default_target_file_size_bytes, 4_294_967_296);
        assert_eq!(config.orphan_gc_ttl, Duration::from_hours(1));
        assert_eq!(config.snapshot_retention, Duration::from_hours(12));
        assert_eq!(config.orphan_gc_max_list_pages, 64);
        assert_eq!(config.orphan_gc_run_budget, Duration::from_secs(30));
        assert_eq!(maintenance_interval, Duration::from_secs(45));
        config
            .validate()
            .expect("resolved override config must validate");
        // Fields outside the promoted set retain their compiled defaults.
        assert_eq!(config.lease_ttl, ForgeConfig::default().lease_ttl);
    }

    /// A zeroed promoted duration resolves through and is rejected by the
    /// downstream `ForgeConfig::validate` fail-closed check.
    ///
    /// # Panics
    /// Panics if `validate` accepts the zero orphan-GC TTL.
    #[test]
    fn resolve_forge_config_zero_value_is_rejected_by_validate() {
        let runtime = ForgeRuntimeConfig {
            orphan_gc_ttl_secs: Some(0),
            ..ForgeRuntimeConfig::default()
        };
        let (config, _) = resolve_forge_config(&runtime);
        assert!(config.validate().is_err());
    }

    /// Production boot rejects a plaintext address discovered from live membership.
    #[test]
    fn production_boot_rejects_http_live_remote_oracle_member() {
        let addresses = HashMap::from([(
            NodeId::new(uuid::Uuid::now_v7()),
            "http://oracle-remote.internal:50052".to_owned(),
        )]);
        let error = validate_remote_oracle_addresses(
            DeploymentProfile::Production,
            addresses.values().map(String::as_str),
        )
        .expect_err("plaintext live membership must fail before publication");
        assert!(error.to_string().contains("must use https://"));
    }
}
