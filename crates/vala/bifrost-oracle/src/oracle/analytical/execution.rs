//! Leader-side Analytical execution handle, session leasing, worker
//! resolution, attempt ownership, and physical metric folding.

use super::*;

/// The exact worker set one Analytical attempt may place tasks on.
///
/// Upstream calls this during task-count assignment and again immediately
/// before execution. Both calls must see the *same* set: the attempt's
/// membership is the immutable [`OracleQueryAttemptCut`], never a live cluster
/// view, so a topology change during the attempt cannot move work onto a node
/// the attempt was never authorized to reach.
#[derive(Debug)]
pub struct AnalyticalWorkerResolver {
    /// Private endpoints of the attempt's ready Oracle participants.
    pub(super) urls: Vec<Url>,
}

impl WorkerResolver for AnalyticalWorkerResolver {
    /// Returns the attempt's frozen worker set.
    ///
    /// # Errors
    ///
    /// Never fails: the set was validated when the attempt cut was frozen.
    fn get_urls(&self) -> Result<Vec<Url>, DataFusionError> {
        Ok(self.urls.clone())
    }
}

/// Node-scoped configuration for the Analytical execution handle.
pub struct AnalyticalExecutionConfig {
    /// This node's own identity, minted as every ticket's source.
    pub node_id: NodeId,
    /// This node's own current Oracle role fence.
    pub oracle_fence: u64,
    /// Short acceptance window a minted stage ticket is valid for.
    pub ticket_ttl: chrono::Duration,
    /// Immutable peer identity every leader-side channel is dialed through.
    pub peer_tls: BifrostPeerTls,
    /// Parquet bytes each distributed scan task reads; `None` keeps
    /// `datafusion-distributed`'s default.
    pub file_scan_bytes_per_task: Option<usize>,
}

/// What one Analytical execution left behind once it drained.
///
/// Every field is observed *after* the attempt settled, so a nonzero retained
/// count is a leak rather than work still in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyticalExecutionEvidence {
    /// Attempt ordinal that produced the returned stream.
    pub attempt: u32,
    /// Supervisor state observed after the attempt settled.
    pub supervisor: AnalyticalSupervisorInspection,
}

/// Live Analytical ownership one half of a node still holds.
///
/// Both counts are read under their owners' locks at one instant. They are the
/// terminal-cleanup assertion: a settled node reads zero for both, and a
/// non-zero count names exactly which half stranded something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyticalLiveOwnership {
    /// Attempts still supervised.
    pub attempts: usize,
    /// Graphs still holding a query-owned runtime and admitted envelope.
    pub graphs: usize,
    /// Graphs retained because their cleanup did not complete.
    ///
    /// A non-zero count is a real leak this node still owns and can name, not a
    /// transient teardown, so it fails readiness rather than being logged away.
    pub cleanup_failures: usize,
}

impl AnalyticalLiveOwnership {
    /// Reports whether this half of the node retains nothing.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.attempts == 0 && self.graphs == 0 && self.cleanup_failures == 0
    }
}

/// Live Analytical ownership across both halves of one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyticalLiveInspection {
    /// What this node still owns as a coordinator.
    pub leader: AnalyticalLiveOwnership,
    /// What this node still owns as a follower.
    pub follower: AnalyticalLiveOwnership,
}

impl AnalyticalLiveInspection {
    /// Reports whether the node retains no Analytical ownership at all.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.leader.is_clean() && self.follower.is_clean()
    }
}

/// What the handle owned at the moment it was shut down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyticalShutdownInspection {
    /// Leader-side supervisor state released by shutdown.
    pub leader: AnalyticalSupervisorInspection,
    /// Follower-side ingress state released by shutdown.
    pub follower: AnalyticalSupervisorInspection,
}

/// Owner of one node's distributed Analytical execution.
///
/// Oracle composes it only in peer mode and routes Analytical-class queries to
/// it. It composes the owners that already exist — the follower ingress, the node
/// supervisor, the spill owner, and Oracle telemetry — and
/// adds only the leader-side session and channel composition.
pub struct AnalyticalExecutionHandle {
    /// This node's own follower ingress, so a leader can also serve stages.
    worker: Arc<AnalyticalStageIngress>,
    /// Node-local supervisor owning leader-side graphs and attempts.
    supervisor: Arc<AnalyticalSupervisor>,
    /// Directory this leader reserves each graph participant's envelope through.
    ///
    /// Absent only where no peer transport was composed, which is a node that
    /// cannot address a participant at all; a leader without it can execute
    /// nothing remote and refuses rather than freezing an unreserved cut.
    peer_transports: Option<Arc<OraclePeerTransportDirectory>>,
    /// Node-scoped identity, budget, and peer-transport configuration.
    config: AnalyticalExecutionConfig,
}

impl fmt::Debug for AnalyticalExecutionHandle {
    /// Reports node identity without rendering owned dependencies.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalExecutionHandle")
            .field("node_id", &self.config.node_id.as_uuid())
            .field("oracle_fence", &self.config.oracle_fence)
            .finish_non_exhaustive()
    }
}

/// The node-scoped owners one Analytical handle is composed from.
///
/// Named together because they are exactly the set a node already has when it
/// composes its Analytical half, and naming them keeps two same-typed shared
/// owners from being transposable at the call site.
pub struct AnalyticalExecutionOwners {
    /// This node's follower ingress, which also hosts the upstream worker.
    pub worker: Arc<AnalyticalStageIngress>,
    /// Node-local supervisor owning graphs, attempts, and the runtime registry.
    pub supervisor: Arc<AnalyticalSupervisor>,
    /// Peer transports the leader reserves participant capacity through.
    pub peer_transports: Option<Arc<OraclePeerTransportDirectory>>,
}

impl fmt::Debug for AnalyticalExecutionOwners {
    /// Reports presence without rendering owned dependencies.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalExecutionOwners")
            .field("peer_transports", &self.peer_transports.is_some())
            .finish_non_exhaustive()
    }
}

impl AnalyticalExecutionHandle {
    /// Composes the handle over this node's existing Analytical owners.
    #[must_use]
    pub fn new(owners: AnalyticalExecutionOwners, config: AnalyticalExecutionConfig) -> Self {
        let AnalyticalExecutionOwners {
            worker,
            supervisor,
            peer_transports,
        } = owners;
        Self {
            worker,
            supervisor,
            peer_transports,
            config,
        }
    }

    /// Reports whether this node can still admit Analytical work.
    ///
    /// Two conditions, both read from owners that already exist. The supervisor
    /// must still be serviceable, and the follower must not be retaining a graph
    /// whose cleanup failed: that graph keeps a supervisor guard, a reservation
    /// residue, and a charged envelope this node can name but cannot return, so
    /// continuing to advertise readiness would send new work to a node that has
    /// already stranded some. Live, healthy graphs and attempts are deliberately
    /// not consulted — ordinary service would otherwise fail readiness — and an
    /// unreadable ownership lock fails closed for the same reason.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.supervisor.is_healthy()
            && self
                .supervisor
                .draining_graphs()
                .is_ok_and(|draining| draining == 0)
            && self
                .worker
                .live()
                .is_ok_and(|follower| follower.cleanup_failures == 0)
    }

    /// Returns the follower ingress this node serves stage operations through.
    #[must_use]
    pub fn worker(&self) -> &Arc<AnalyticalStageIngress> {
        &self.worker
    }

    /// Returns this node's leader-side supervisor.
    #[must_use]
    pub fn supervisor(&self) -> &Arc<AnalyticalSupervisor> {
        &self.supervisor
    }

    /// Reports what this node still owns, leader and follower, without releasing it.
    ///
    /// This is the terminal-cleanup probe: after every query on a node has
    /// settled, both halves must read zero. Unlike [`Self::shutdown`] it takes
    /// nothing away, so a journey can assert a clean node and then keep using it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned.
    pub fn live(&self) -> Result<AnalyticalLiveInspection, BifrostError> {
        Ok(AnalyticalLiveInspection {
            leader: AnalyticalLiveOwnership {
                attempts: self.supervisor.live_attempts()?,
                graphs: self.supervisor.live_graphs()?,
                // Leader-side cleanup is joined inline by the attempt owner, so
                // there is no retained-failure state on this half to report.
                cleanup_failures: 0,
            },
            follower: self.worker.live()?,
        })
    }

    /// Installs one Analytical attempt and returns its leader session.
    ///
    /// This is the seam Oracle's raw-SQL harness leases through. Everything
    /// before it — validation, classification, the participant cut, providers,
    /// audit — is the production path unchanged; everything after it plans and
    /// executes distributed because of the three things installed here: the
    /// query-owned runtime resolved from the registered graph, the frozen
    /// worker set, and the signing channel resolver.
    ///
    /// The leader admits nothing here. The query envelope this attempt already
    /// holds is *moved* out of `admitted` and into the supervisor graph, which
    /// owns it until the graph is released. One query therefore charges one
    /// leader envelope and installs one `DataFusion` pool, and every operator
    /// and exchange on this node allocates from that same pool.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when `admitted` holds
    /// no live envelope to transfer, [`BifrostError::Internal`] when the
    /// supervisor is shutting down or a participant endpoint is not a valid
    /// URL.
    pub(in crate::oracle) fn lease_session(
        &self,
        inputs: AnalyticalLeaseInputs<'_>,
    ) -> Result<(SessionContext, AnalyticalAttemptOwnership), BifrostError> {
        let AnalyticalLeaseInputs {
            attempt,
            cut,
            context,
            admitted,
            config,
            deadline,
        } = inputs;
        let graph = AnalyticalGraphKey::new(attempt.public_query_id, attempt.datafusion_query_id);
        // Read from the immutable cut, not from a reservation: node identity,
        // endpoint, and fence are all frozen before anything is reserved, so
        // planning has everything it needs while the followers are still
        // uncharged. Nothing here issues an RPC.
        let remote = self.remote_participants(cut.oracles())?;
        // Transferred, never re-acquired: this query's envelope moves from the
        // admission guard into the graph, so nothing downstream can charge the
        // process governor a second time for the same query.
        let resources = admitted
            .take_query_resources()
            .ok_or(BifrostError::QueryAdmissionRejected)?;
        let runtime = resources.execution().clone();
        let graph_guard = match self.supervisor.register_graph(graph, resources, runtime) {
            Ok(guard) => guard,
            // The refusal hands the envelope straight back rather than
            // consuming it, so it is restored to the same permit it was taken
            // from. Dropping it here would strand this query's whole grant on
            // a node that never registered a graph to release it.
            Err((returned, error)) => {
                admitted.restore_query_resources(*returned);
                return Err(error);
            }
        };
        let attempt_guard = self.supervisor.spawn_attempt(AnalyticalAttemptKey::new(
            attempt.public_query_id,
            attempt.datafusion_query_id,
            StageId::new(0),
            None,
            AnalyticalAttemptNumber::ZERO,
        ))?;
        let key = attempt_guard.key();
        let cancel = attempt_guard.cancellation().clone();
        let egressed = attempt_guard.egress_flag();
        let lifecycle = AnalyticalGraphLifecycle::start(
            graph,
            Arc::clone(&self.supervisor),
            self.peer_transports.clone(),
            remote.clone(),
            ReserveNodeSlotsRequest {
                query_id: QueryId::new(graph.public_query_id.as_uuid()),
                leader_node_id: self.config.node_id,
                leader_fencing_token: self.config.oracle_fence,
                expires_at: cut.deadline(),
                graph: AnalyticalGraphRef {
                    public_query_id: graph.public_query_id.as_uuid(),
                    datafusion_query_id: graph.datafusion_query_id.as_uuid(),
                },
            },
            deadline,
            AnalyticalGraphLifecycleOwners {
                attempt: Some(attempt_guard),
                graph_guard: Some(graph_guard),
            },
        )?;
        let session = self.leader_session(
            AnalyticalSessionInputs {
                context,
                snapshot_digest: &attempt.snapshot_digest,
                urls: remote.into_iter().map(|(url, _)| url).collect(),
                participants: lifecycle.participants(),
                permission_digest: &attempt.permission_digest,
                config,
            },
            graph,
            cut.deadline().timestamp_millis(),
        )?;
        Ok((
            session,
            AnalyticalAttemptOwnership {
                key,
                cancel,
                egressed,
                lifecycle,
            },
        ))
    }

    /// Makes `state` the planning-only session the pinned distributed build
    /// runs in, from its first logical step to its physical root.
    ///
    /// This session exists so a candidate plan can be *proposed* before this
    /// query owns anything Analytical. It keeps the admitted query's own
    /// state, catalog, runtime, and grant-derived config, and adds what the
    /// pinned planner consults: its own planner and optimizer settings, the
    /// union, live-leaf and published-source placement rules, and the configured scan bytes per
    /// task. The logical optimizer runs in this session too, so it rewrites
    /// the plan under the settings the distributed planner expects; the
    /// planner disables physical uncorrelated scalar subqueries, for one,
    /// and relies on the optimizer having turned each into a join. The frozen
    /// worker set is bound later by [`Self::bind_planning_workers`], once live
    /// discovery has fixed the roster. Task counts, leaf splitting, and the
    /// plan's encoding are upstream's own. It deliberately installs no channel
    /// resolver: channels are resolved from the execution `TaskContext`, which
    /// only the authoritative leader session supplies, so nothing built here
    /// can dial a peer.
    ///
    /// Composing it performs no supervisor mutation, no resource transfer, no
    /// participant publication, and no IO.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when a distributed
    /// planner option is refused.
    pub(in crate::oracle) fn planning_state(
        &self,
        state: SessionState,
    ) -> Result<SessionState, BifrostError> {
        let mut state = super::super::live::LiveUnionBoundary::install(
            datafusion::execution::session_state::SessionStateBuilder::new_from_existing(state),
        )
        .with_physical_optimizer_rule(Arc::new(super::super::verification::PublishedBoundary))
        .with_distributed_planner()
        .build();
        let config = state.config_mut();
        // Bifrost's scan is one union of this table's source kinds —
        // published Iceberg, leader hot files, and the leader-owned live
        // Scribe leaf. Upstream's isolator would give that union one task per child
        // and therefore place a plan the leader alone can read below a network
        // boundary, where the codec is asked to serialize leaves that exist
        // only on this node.
        config
            .set_distributed_children_isolator_unions(false)
            .map_err(|_| BifrostError::QueryExecutionFailed)?;
        // The leader's only user codec. The execution session is built from
        // this session's configuration, so it carries the codec without
        // installing it again.
        config.set_distributed_user_codec(super::super::vortex_scan::vortex_stage_codec());
        config.set_distributed_desired_task_count_handler(
            super::super::verification::PublishedBoundary::task_count,
        );
        if let Some(bytes) = self.config.file_scan_bytes_per_task {
            config
                .set_distributed_file_scan_config_bytes_per_partition(bytes)
                .map_err(|_| BifrostError::QueryExecutionFailed)?;
        }
        Ok(state)
    }

    /// Binds the frozen roster's remote Oracles as the workers of `planning`,
    /// a session [`Self::planning_state`] composed, before its physical root
    /// is built.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when a participant endpoint in the
    /// frozen cut is not a valid URL.
    pub(in crate::oracle) fn bind_planning_workers(
        &self,
        planning: &SessionContext,
        oracles: &[OracleQueryParticipant],
    ) -> Result<(), BifrostError> {
        let urls = self
            .remote_participants(oracles)?
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>();
        planning
            .state_ref()
            .write()
            .config_mut()
            .set_distributed_worker_resolver(AnalyticalWorkerResolver { urls });
        Ok(())
    }

    /// Moves one query's running-registry owner onto its already-registered graph.
    ///
    /// # Errors
    ///
    /// Returns `owner` unchanged when the graph cannot accept it, so a refused
    /// transfer leaves the caller holding the only thing that can retire the
    /// public entry.
    pub(in crate::oracle) fn retain_running_query(
        &self,
        graph: AnalyticalGraphKey,
        owner: RunningQueryTerminalOwner,
    ) -> Result<(), Box<RunningQueryTerminalOwner>> {
        self.supervisor.retain_running_query(graph, owner)
    }

    /// Releases every leader and follower owner this handle still holds.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned.
    pub async fn shutdown(self) -> Result<AnalyticalShutdownInspection, BifrostError> {
        let follower = self.worker.shutdown().await?;
        let leader = self.supervisor.shutdown()?;
        Ok(AnalyticalShutdownInspection { leader, follower })
    }

    /// Builds the leader session one attempt plans and executes through.
    ///
    /// The session carries three things nothing else installs: the query-owned
    /// runtime resolved from the registered graph, the frozen worker set, and
    /// the signing channel resolver bound to this query's coordinator identity.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when a participant endpoint is not a
    /// valid URL or the graph's runtime is not registered.
    fn leader_session(
        &self,
        inputs: AnalyticalSessionInputs<'_>,
        graph: AnalyticalGraphKey,
        deadline_ms: i64,
    ) -> Result<SessionContext, BifrostError> {
        let AnalyticalSessionInputs {
            context,
            snapshot_digest,
            urls,
            participants,
            permission_digest,
            mut config,
        } = inputs;
        let runtime = self.supervisor.graph_runtime(graph)?;
        // The graph's grant sets only the execution-time sort-merge
        // reservation; the retained partitions stay exactly as planned.
        config = runtime.configure(config);
        let identity = Arc::new(AnalyticalCoordinatorIdentity {
            source_node_id: self.config.node_id,
            source_fence: self.config.oracle_fence,
            tenant_id: context.data_tenant_id,
            graph,
            snapshot_digest: snapshot_digest.to_owned(),
            attempt: u32::from(AnalyticalAttemptNumber::ZERO.as_u8()),
            // Placeholder only. The resolver substitutes each destination's own
            // frozen reservation before any channel to it is built, because a
            // follower honours only the reservation it granted itself.
            reservation_id: String::new(),
            permission_digest: permission_digest.to_owned(),
        });
        // The cell, not a cut: the frozen set is published into it once every
        // participant has accepted its reservation, which is after this session
        // is built. Everything downstream — this leader's own channels and every
        // follower that becomes a coordinator beneath it — then addresses that
        // exact set, so no membership change can add, remove, or re-fence a
        // destination mid-attempt, and no channel resolves before it exists.
        let resolver = AnalyticalChannelResolver::new(
            identity,
            self.config.peer_tls.clone(),
            participants,
            AnalyticalStageSigning {
                absolute_deadline_ms: deadline_ms,
                ticket_ttl: self.config.ticket_ttl,
            },
        );
        config.set_distributed_worker_resolver(AnalyticalWorkerResolver { urls });
        config.set_distributed_channel_resolver(resolver);
        // `config` comes from the planning session, which installed the Vortex
        // stage codec as its only user codec; followers install the same one
        // codec. Install no other here: upstream stores user codecs as an
        // ordered list and encodes the position of the codec that matched, so
        // an extra entry shifts every position past it and the follower
        // refuses the plan with "Can't find required codec in codec list".
        let state = datafusion::execution::session_state::SessionStateBuilder::new()
            .with_default_features()
            .with_config(config)
            .with_runtime_env(Arc::clone(runtime.runtime()))
            .with_distributed_planner()
            .build();
        Ok(SessionContext::new_with_state(state))
    }

    /// Projects the remote participants this attempt may address, without IO.
    ///
    /// The coordinator excludes itself. A leader is already an Oracle in its own
    /// pinned cut, so keeping it in the worker set would make this node dispatch
    /// stage operations to its own ingress — which would admit a *second*
    /// Analytical query envelope for a query whose envelope this node already
    /// holds, and would ask the supervisor to register a graph it has already
    /// registered for the leader lease. A cut with no remote Oracle therefore
    /// yields an empty worker set, and the attempt executes entirely on the
    /// leader, which is the correct shape for a single-node deployment.
    ///
    /// Nothing is reserved here: identity, endpoint, and fence are already
    /// immutable in the cut, which is what lets planning run to completion
    /// before any follower is charged.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when a participant endpoint is not a
    /// valid URL, which would otherwise leave a worker unreachable and unsigned.
    fn remote_participants(
        &self,
        oracles: &[OracleQueryParticipant],
    ) -> Result<Vec<(Url, DispatchCandidate)>, BifrostError> {
        oracles
            .iter()
            .filter(|participant| participant.node_id != self.config.node_id)
            .map(|participant| {
                let url =
                    Url::parse(&participant.endpoint).map_err(|error| BifrostError::Internal {
                        detail: format!(
                            "Oracle analytical participant endpoint is not a valid URL: {error}"
                        ),
                    })?;
                Ok((
                    url,
                    DispatchCandidate {
                        node_id: participant.node_id,
                        role: wyrd_spec::vala::api::ClusterRole::Oracle,
                        worker_fence: participant.fencing_token,
                        endpoint: Some(participant.endpoint.clone()),
                    },
                ))
            })
            .collect()
    }
}

/// Everything one admitted attempt needs to lease its distributed session.
///
/// The values are fixed before the leader's envelope moves onto the graph
/// supervisor, so they travel as one group rather than as seven parameters that
/// a caller could reorder.
pub(in crate::oracle) struct AnalyticalLeaseInputs<'a> {
    /// Public and `DataFusion` query identities for this attempt.
    pub(in crate::oracle) attempt: &'a AnalyticalAttemptContext,
    /// The immutable signed participant cut every stage reads.
    pub(in crate::oracle) cut: &'a OracleQueryAttemptCut,
    /// Authenticated principal, tenant, and audit correlation.
    pub(in crate::oracle) context: &'a AuthorizedQueryContext,
    /// Admission guard whose query envelope is transferred onto the graph.
    pub(in crate::oracle) admitted: &'a mut AdmittedQueryGuard,
    /// The exact `SessionConfig` the retained physical root was built with.
    pub(in crate::oracle) config: datafusion::prelude::SessionConfig,
    /// One absolute execution deadline shared by every stage.
    pub(in crate::oracle) deadline: Instant,
}

/// The leader-session inputs one attempt composes its distributed session from.
///
/// These are read from the request before its admitted envelope is moved onto
/// the supervisor, which is why they travel as a group rather than as a
/// borrowed request.
struct AnalyticalSessionInputs<'a> {
    /// Authenticated principal, tenant, and audit correlation.
    context: &'a AuthorizedQueryContext,
    /// Pinned snapshot digest of the attempt's cut.
    snapshot_digest: &'a str,
    /// Frozen participant endpoints this attempt plans across.
    ///
    /// Read from the immutable cut rather than from the reservation, because
    /// planning happens before anything is reserved.
    urls: Vec<Url>,
    /// Graph-owned cell every channel this attempt opens resolves its cut from.
    participants: Arc<OnceLock<Arc<AnalyticalParticipantCut>>>,
    /// Digest of the leader-authorized permissions for this query.
    permission_digest: &'a str,
    /// The exact `SessionConfig` the retained root was planned with.
    ///
    /// Reused verbatim so admission supplies the runtime and pool only; the
    /// channel resolver is the one thing this session adds to it.
    config: datafusion::prelude::SessionConfig,
}

/// The per-query identities one Analytical attempt is leased under.
///
/// These are the parts of the coordinator identity that a caller allocates
/// rather than the handle: the two query identities and the three digests the
/// leader already resolved for the attempt.
#[derive(Debug, Clone)]
pub struct AnalyticalAttemptContext {
    /// The one client-visible identity of this query.
    pub public_query_id: PublicQueryId,
    /// The private distributed-graph identity of this attempt.
    pub datafusion_query_id: DataFusionQueryId,
    /// Pinned snapshot digest of the attempt's immutable cut.
    pub snapshot_digest: String,
    /// Digest of the leader-authorized permissions for this query.
    pub permission_digest: String,
}

/// Graph and attempt ownership retained for one Analytical attempt.
///
/// The two guards are kept together because they release in a fixed order:
/// the attempt returns its exchange-buffer and memory children to the query
/// envelope, and only then does the graph return the envelope itself. Dropping
/// this value settles both, which is what makes a cancelled or abandoned
/// attempt return capacity instead of stranding it.
pub struct AnalyticalAttemptOwnership {
    /// The attempt every descendant of this ownership binds to.
    key: AnalyticalAttemptKey,
    /// Cancellation child covering every descendant of the attempt.
    cancel: CancellationToken,
    /// Egress fence shared with the supervisor's attempt state.
    ///
    /// Cloned from the attempt guard the lifecycle owns, because the fence
    /// outlives that guard: settlement evidence still has to say whether rows
    /// left the node.
    egressed: Arc<std::sync::atomic::AtomicBool>,
    /// The graph's whole lifecycle, owned here and nowhere else.
    ///
    /// Dropping this ownership drops the lifecycle, which revokes every
    /// follower and aborts every local driver before the drop returns.
    pub(in crate::oracle) lifecycle: AnalyticalGraphLifecycle,
}

impl AnalyticalAttemptOwnership {
    /// Returns the exact attempt every descendant of this ownership binds to.
    #[must_use]
    pub const fn key(&self) -> AnalyticalAttemptKey {
        self.key
    }

    /// Returns the cancellation child covering every descendant of the attempt.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Records that result data produced under this attempt left the node.
    pub fn record_egress(&self) {
        self.egressed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Reports whether result data already left the node under this attempt.
    #[must_use]
    pub fn egressed(&self) -> bool {
        self.egressed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Moves the admission owner into the graph that holds this query's envelope.
    ///
    /// Both seams use this: the attempt, which holds no query stream,
    /// and the production stream at its terminal. Storing the permit on the
    /// graph is what makes admission follow ownership — a graph retained as
    /// `Draining` keeps the envelope *and* the counters charged, so a queued
    /// waiter is not handed capacity this node has not actually returned.
    ///
    /// The guard must already be cycle-free: take this ownership out of it
    /// first, or the graph would come to own a handle to itself.
    ///
    /// # Errors
    ///
    /// Returns the guard unchanged when the graph is gone or already retains a
    /// permit, leaving the caller responsible for releasing it.
    pub(in crate::oracle) fn retain_admission(
        &self,
        admitted: AdmittedQueryGuard,
    ) -> Result<(), Box<AdmittedQueryGuard>> {
        self.lifecycle.retain_admission(admitted)
    }

    /// Hands this query's started plan and scan sink to its graph lifecycle.
    ///
    /// The fold has to outlive the result stream and be bounded by something,
    /// and the graph is the only owner that is both: it is still registered
    /// after the stream is dropped, and it already holds the query's absolute
    /// deadline.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the graph is no
    /// longer registered active or already retains a fold, and
    /// [`BifrostError::Internal`] when the graph lock is poisoned.
    pub(in crate::oracle) fn retain_metric_fold(
        &self,
        fold: AnalyticalGraphMetricFold,
    ) -> Result<(), BifrostError> {
        self.lifecycle.retain_metric_fold(fold)
    }

    /// Reserves and publishes this graph's participant cut, once, before dispatch.
    ///
    /// # Errors
    ///
    /// Returns the error reported by
    /// `AnalyticalGraphLifecycle::publish_participants`.
    pub async fn publish_participants(&mut self) -> Result<(), BifrostError> {
        self.lifecycle.publish_participants().await
    }

    /// Settles the attempt and then releases its graph, in that order.
    ///
    /// Runs the graph's one cleanup sequence inline on the caller. Dropping
    /// this value instead revokes every follower at once, but only settling
    /// records the attempt's real outcome and confirms the envelope idle
    /// before it is returned. A leader stream that ended — for any reason —
    /// calls this so follower work is cancelled before the query envelope is
    /// returned.
    ///
    /// # Errors
    ///
    /// Returns the error reported by `AnalyticalGraphLifecycle::settle` when
    /// cleanup cannot be confirmed, and
    /// [`BifrostError::QueryExecutionFailed`] when the graph supervised no
    /// attempt to report.
    pub async fn settle(
        mut self,
        outcome: AnalyticalAttemptOutcome,
    ) -> Result<AnalyticalAttemptRelease, BifrostError> {
        self.lifecycle
            .settle(outcome)
            .await?
            .ok_or(BifrostError::QueryExecutionFailed)
    }
}

/// One completed query's own physical-plan identity and retained spill evidence.
///
/// Folded once, from the executed plan, after its stream is dropped. Every
/// field is read off the production plan rather than reconstructed, so a
/// journey asserting on it is asserting on what actually ran.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnalyticalPhysicalEvidence {
    /// Output-sort field names, in output order.
    pub sort_schema: Vec<String>,
    /// Output-sort ordering, rendered exactly as the plan holds it.
    pub sort_ordering: String,
    /// Times the output sort spilled a run to scratch.
    pub spill_count: u64,
    /// Bytes the output sort wrote to scratch.
    pub spilled_bytes: u64,
    /// Rows the output sort wrote to scratch.
    pub spilled_rows: u64,
    /// Distinct grouping-column types every aggregate in the plan groups on.
    ///
    /// A plan that groups on the wide sort key rather than the narrow join key
    /// would carry `Utf8` here, which is the shape the baseline refuses.
    pub aggregate_group_types: Vec<String>,
    /// Field names of each equi-join's left-input child, in plan order.
    ///
    /// Hash and sort-merge joins both count: the retained planning shape
    /// disables hash joins at the memory floor, so which operator a query
    /// carries is decided by the grant rather than by the statement.
    pub join_build_schemas: Vec<Vec<String>>,
}

/// One graph's deferred physical-metric fold, awaited inside its own deadline.
///
/// Retained on the graph rather than awaited in the result stream's tail
/// because the fold is unbounded on its own: upstream reports follower metrics
/// only after the coordinator channel closes, and a follower that never answers
/// would otherwise hold the query's terminal open forever. The graph's
/// lifecycle already owns one absolute deadline covering execution, cleanup,
/// and settlement, so the fold becomes one more descendant of it.
pub(in crate::oracle) struct AnalyticalGraphMetricFold {
    /// The follower-metric fold, yielding the metric-carrying plan it built.
    ///
    /// Upstream returns the executed stages' metrics by *rewriting* the plan,
    /// not by mutating the one this process planned: a local stage is
    /// serialized to its worker and executed as a separate instance, so the
    /// planned nodes never see a counter. The rewritten plan is therefore the
    /// only place the executed sort's spill counters exist.
    ///
    /// The rewrite's own error is carried rather than erased: the plan this
    /// struct also holds was never executed as the coordinator's metric
    /// carrier, so substituting it for a failed rewrite would publish an
    /// unexecuted plan's evidence as the query's.
    fold:
        futures_util::future::BoxFuture<'static, datafusion::error::Result<Arc<dyn ExecutionPlan>>>,
    /// The attempt's profile, which the metric-carrier plan's operator
    /// metrics fold into once the fold settles.
    ///
    /// The graph, not the admission guard, owns an Analytical root, so the
    /// root is gone before the graph waits for the envelope's children.
    profile: Arc<super::super::profile::QueryProfile>,
    /// The executed coordinator plan, taken by a settled fold.
    ///
    /// A fold dropped unsettled — a failed, cancelled, or expired graph —
    /// snapshots the leader's own operator values from it into a requested
    /// profile, reporting the remote stages as missing, before the plan and
    /// its reservations are released with the fold.
    unfolded: Option<Arc<dyn ExecutionPlan>>,
}

impl Drop for AnalyticalGraphMetricFold {
    /// Snapshots the unsettled coordinator plan into a requested profile.
    fn drop(&mut self) {
        if let Some(plan) = self.unfolded.take() {
            self.profile.snapshot_unfolded(plan.as_ref());
        }
    }
}

impl fmt::Debug for AnalyticalGraphMetricFold {
    /// Reports that a fold is retained without rendering the plan or future.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalGraphMetricFold")
            .finish_non_exhaustive()
    }
}

impl AnalyticalGraphMetricFold {
    /// Composes one graph's fold over an executed plan and its scan sink,
    /// folding the result into `profile`.
    pub(in crate::oracle) fn new(
        plan: Arc<dyn ExecutionPlan>,
        sink: Arc<super::super::exec::RemoteScanMetrics>,
        profile: Arc<super::super::profile::QueryProfile>,
    ) -> Self {
        Self {
            fold: Box::pin(super::super::exec::record_distributed_scan_metrics(
                Arc::clone(&plan),
                sink,
            )),
            profile,
            unfolded: Some(plan),
        }
    }

    /// Composes one fold over an arbitrary future, for lifecycle-order tests.
    #[cfg(all(test, feature = "test-support"))]
    pub(in crate::oracle) fn from_future(
        fold: futures_util::future::BoxFuture<
            'static,
            datafusion::error::Result<Arc<dyn ExecutionPlan>>,
        >,
    ) -> Self {
        Self {
            fold,
            profile: Arc::new(super::super::profile::QueryProfile::requested(None)),
            unfolded: None,
        }
    }

    /// Awaits the follower fold, folds the metric-carrier plan's operator
    /// metrics into the attempt's profile, then reads the plan's own
    /// output-sort evidence.
    ///
    /// The caller bounds this; nothing here imposes a second timer.
    ///
    /// # Errors
    ///
    /// Returns the rewrite's own error. A failed rewrite yields no evidence at
    /// all: the plan this process built was never the coordinator's metric
    /// carrier, so there is no second plan to read instead.
    pub(in crate::oracle) async fn settle(
        mut self,
    ) -> datafusion::error::Result<Option<AnalyticalPhysicalEvidence>> {
        let executed = (&mut self.fold).await?;
        // The rewritten plan replaces the coordinator's own; only it is
        // snapshotted, so the unsettled plan is released here.
        drop(self.unfolded.take());
        // The rewritten plan is the only place the executed stages exist as one
        // tree, and the evidence read below is a projection of it. Rendering it
        // here is what makes a missing sort, aggregate, or join diagnosable
        // without re-running the query under a different build.
        tracing::debug!(
            target: "wyrd::oracle::analytical",
            plan = %datafusion::physical_plan::displayable(executed.as_ref()).indent(true),
            "analytical metric-carrier plan"
        );
        self.profile.fold_distributed_root(executed.as_ref());
        Ok(super::super::exec::output_sort_evidence(&executed))
    }
}

/// The two guards one leader graph hands to its lifecycle at registration.
///
/// Named rather than passed positionally because both are `Option`-shaped in
/// the lifecycle and transposing them would move the release order — attempt
/// before graph — that keeps the query envelope from being stranded.
pub(in crate::oracle) struct AnalyticalGraphLifecycleOwners {
    /// The graph's own attempt, joined by settlement and aborted by drop.
    pub(in crate::oracle) attempt: Option<AnalyticalAttemptGuard>,
    /// The graph's registration, disarmed once the lifecycle owns it.
    ///
    /// Handing it over is what stops a guard's `Drop` from removing a graph
    /// the lifecycle is still settling; the lifecycle itself releases through
    /// the supervisor rather than through this guard.
    pub(in crate::oracle) graph_guard: Option<AnalyticalGraphGuard>,
}
