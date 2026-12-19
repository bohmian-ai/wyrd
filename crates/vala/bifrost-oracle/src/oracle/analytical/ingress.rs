//! Follower-side Analytical stage ingress, request verification, and
//! graph-scoped worker activation.

use super::*;

/// Complete construction inputs for one follower [`AnalyticalStageIngress`].
///
/// Naming the dependencies keeps the two shared owners — the server authority
/// and the node supervisor — from being transposable at a call site, and keeps
/// the resource root and spill owner explicit rather than reachable through a
/// process global.
pub struct AnalyticalStageIngressConfig {
    /// This follower's own node identity, bound as every ticket's audience.
    pub node_id: NodeId,
    /// This follower's own current Oracle role fence.
    pub oracle_fence: u64,
    /// Server-owned authority every stage operation is checked against.
    pub authority: Arc<dyn OracleStageAuthority>,
    /// Node-local supervisor owning graphs, attempts, and the runtime registry.
    pub supervisor: Arc<AnalyticalSupervisor>,
    /// Grant owner this follower activates graph leases from.
    ///
    /// A graph does not get its own capacity book: it takes the envelope the
    /// leader's open grant stream already charged on this node, which is what
    /// makes a follower's charge for a distributed plan the one the leader was
    /// told it would be, and what lets that stream's end end the graph.
    pub reservations: Arc<ReservationRegistry>,
    /// Outbound capability a middle stage on this node signs its peers with.
    pub egress: Arc<AnalyticalStageEgress>,
    /// The node's warehouse store every stage scan on this node reads through.
    pub objects: Arc<BifrostIcebergStorage>,
    /// The process workload manager whose CPU lanes every authorized stage
    /// message, and every poll of its response, runs on.
    pub workloads: wyrd_runtime::resources::WorkloadManager,
}

/// Authenticated follower entry point for Analytical stage operations.
///
/// This is the node-local owner that turns an authenticated stage operation
/// into supervised distributed work. The ordering it enforces is the whole
/// point of the type: nothing decodes a plan, reads the task cache, constructs
/// a provider, or touches storage until
/// [`OracleStageAuthority::authorize_stage`] has returned *and* the graph's own
/// retained authority has authorized the message, and the headers the upstream
/// worker resolves its runtime from are derived from the *verified* claims
/// rather than from anything the caller supplied.
///
/// The ingress owns the follower's graphs because a graph spans several
/// separate stage calls: it is activated by whichever authorized message for it
/// arrives first and released when the graph is torn down, not when any one call
/// returns. Activation, reuse, and the transition to draining are all serialized
/// on one graph mutex, which is what makes exactly-once activation and
/// exactly-once settlement signalling the same, single decision.
pub struct AnalyticalStageIngress {
    /// This follower's own node identity, bound as every ticket's audience.
    node_id: NodeId,
    /// This follower's own current Oracle role fence.
    oracle_fence: u64,
    /// Server-owned authority every stage operation is checked against.
    authority: Arc<dyn OracleStageAuthority>,
    /// Node-local supervisor owning graphs, attempts, and the runtime registry.
    supervisor: Arc<AnalyticalSupervisor>,
    /// Grant owner this follower activates graph leases from and whose
    /// stream closes the settlement driver watches.
    reservations: Arc<ReservationRegistry>,
    /// This follower's graphs, each in exactly one state, under one mutex.
    graphs: Mutex<HashMap<AnalyticalGraphKey, AnalyticalGraphEntry>>,
    /// Outbound capability this node's own middle stages sign through.
    egress: Arc<AnalyticalStageEgress>,
    /// The node's warehouse store every graph worker's stage scans read through.
    objects: Arc<BifrostIcebergStorage>,
    /// The process workload manager whose CPU lanes stage work runs on.
    workloads: wyrd_runtime::resources::WorkloadManager,
    /// Bounded queue the caller-drop path hands graphs to for settlement.
    ///
    /// Cleared by shutdown, which is how the driver learns to finish. A send
    /// that cannot be made is recorded as a cleanup failure on the graph; it is
    /// never quietly downgraded to a spawn or a successful terminal.
    settlement: Mutex<Option<mpsc::Sender<GraphSettlementCommand>>>,
    /// The one settlement driver, owned and joined by this ingress.
    driver: Mutex<Option<JoinHandle<()>>>,
    /// Whether this ingress still admits new stage work.
    accepting: AtomicBool,
    /// Test-tier one-shot pause of one `ExecuteTask` after graph activation.
    #[cfg(feature = "test-support")]
    execute_pause: Mutex<Option<Arc<AnalyticalExecutePause>>>,
}

/// Test seam that holds one follower `ExecuteTask` open at a real boundary.
///
/// Armed by a journey before it starts a distributed query. The first
/// `ExecuteTask` this follower authorizes is held after its `GraphLease` is
/// active and before it can consume any source, which is the only window in
/// which peer loss or cancellation is observable as "the follower had the
/// graph and had produced nothing". Every later `ExecuteTask` passes straight
/// through, so arming one pause never stalls the rest of the graph.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct AnalyticalExecutePause {
    /// Ensures exactly one `ExecuteTask` is held.
    claimed: AtomicBool,
    /// Wakes the journey once that task is holding.
    paused: tokio::sync::Notify,
    /// Records permission for the held task to continue.
    released: AtomicBool,
    /// Wakes the held task once the journey is done with it.
    release: tokio::sync::Notify,
}

#[cfg(feature = "test-support")]
impl AnalyticalExecutePause {
    /// Waits until one `ExecuteTask` is held with its graph lease active.
    pub async fn wait_paused(&self) {
        while !self.claimed.load(Ordering::Acquire) {
            self.paused.notified().await;
        }
    }

    /// Reports whether an `ExecuteTask` has reached the seam.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }

    /// Releases the held task so the graph may finish or fail normally.
    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.release.notify_waiters();
    }

    /// Holds only the first `ExecuteTask` and lets every later one proceed.
    async fn hold(&self) {
        if self
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.paused.notify_waiters();
        while !self.released.load(Ordering::Acquire) {
            self.release.notified().await;
        }
    }
}

impl fmt::Debug for AnalyticalStageIngress {
    /// Reports the configured budget without rendering owned dependencies.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalStageIngress")
            .field("accepting", &self.accepting.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl AnalyticalStageIngress {
    /// Settles every graph this node must release, and cancels each at its
    /// deadline or when its leader's grant stream ends.
    ///
    /// The single asynchronous owner of follower settlement. It has three reasons
    /// to wake — a command on its bounded queue, the earliest signed graph deadline
    /// coming due, and a leader grant stream ending — and it serves all three from
    /// one task. Settlement itself is synchronous and runs inline: graph release
    /// does not wait for dependency-owned teardown, so no settlement can hold the
    /// driver past another graph's deadline.
    ///
    /// It holds only a [`Weak`] back-reference, so the ingress's own join handle
    /// cannot keep the ingress alive; a settlement that completes after the node is
    /// gone simply has no entry left to update. Returning ends the driver, which is
    /// what [`AnalyticalStageIngress::shutdown`] joins.
    async fn drive_graph_settlements(
        mut commands: mpsc::Receiver<GraphSettlementCommand>,
        ingress: Weak<Self>,
        grant_closed: Arc<tokio::sync::Notify>,
    ) {
        let mut queue_closed = false;
        loop {
            // Every deadline is rescanned from the graph map on every wake rather
            // than tracked incrementally: the map is the one lifecycle inventory,
            // and a second copy of it could disagree with the state that authorizes
            // work against the same graph.
            let next_deadline = match ingress.upgrade() {
                Some(node) => match node.expire_due_graphs(Utc::now()) {
                    Ok((due, next)) => {
                        for settlement in due {
                            settlement.settle(&ingress);
                        }
                        next
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "Oracle analytical settlement driver cannot read graph deadlines"
                        );
                        None
                    }
                },
                None => None,
            };
            if queue_closed {
                return;
            }
            let timer = next_deadline.map(|deadline_ms| {
                let remaining = deadline_ms.saturating_sub(Utc::now().timestamp_millis());
                tokio::time::sleep(Duration::from_millis(u64::try_from(remaining).unwrap_or(0)))
            });
            tokio::select! {
                command = commands.recv(), if !queue_closed => match command {
                    Some(GraphSettlementCommand::Wake) => {}
                    Some(GraphSettlementCommand::Settle(settlement)) => {
                        settlement.settle(&ingress);
                    }
                    None => queue_closed = true,
                },
                () = async {
                    timer
                        .expect("the timer branch is enabled only when a deadline exists")
                        .await;
                }, if timer.is_some() => {}
                // A closed grant is found by the rescan at the top of the loop.
                () = grant_closed.notified(), if !queue_closed => {}
            }
        }
    }

    /// Builds the follower ingress and starts its one settlement driver.
    ///
    /// No upstream worker is built here. Each graph builds its own from
    /// [`AnalyticalSessionBuilder`] over the supervisor's runtime registry, so a
    /// stage whose graph is not registered — an invalidated attempt, a sibling
    /// graph, a forged identity — fails to build a session rather than silently
    /// falling back to a process runtime, and upstream's task cache is scoped to
    /// the graph that filled it rather than to this node's whole lifetime.
    ///
    /// The driver is started here and joined by [`Self::shutdown`], so no
    /// settlement task can outlive the ingress. It holds only a
    /// [`Weak`] reference back, so the ingress's own join handle does not form a
    /// reference cycle that would keep the node alive forever.
    ///
    /// # Panics
    ///
    /// Never panics. Constructed outside a Tokio runtime the driver is simply
    /// absent, and every settlement signal is then recorded as a cleanup
    /// failure rather than silently dropped.
    #[must_use]
    pub fn new(config: AnalyticalStageIngressConfig) -> Arc<Self> {
        let AnalyticalStageIngressConfig {
            node_id,
            oracle_fence,
            authority,
            supervisor,
            reservations,
            egress,
            objects,
            workloads,
        } = config;
        // Sized from the one capacity root that already bounds graph
        // admission, so the queue can always hold every graph this node is
        // permitted to own at once and there is no second capacity setting.
        // Two commands per graph: at most one activation wake and one terminal
        // settlement can be outstanding for any admitted graph at a time.
        let (sender, receiver) = mpsc::channel(
            reservations
                .max_concurrent_graphs()
                .saturating_mul(2)
                .max(1),
        );
        let grant_closed = reservations.grant_closed();
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let driver = if let Ok(handle) = tokio::runtime::Handle::try_current() {
                Some(handle.spawn(Self::drive_graph_settlements(
                    receiver,
                    Weak::clone(weak),
                    grant_closed,
                )))
            } else {
                tracing::warn!(
                    "Oracle analytical follower ingress was built outside a runtime; \
                     caller-drop settlement is unavailable"
                );
                None
            };
            Self {
                node_id,
                oracle_fence,
                authority,
                supervisor,
                reservations,
                graphs: Mutex::new(HashMap::new()),
                egress,
                objects,
                workloads,
                settlement: Mutex::new(Some(sender)),
                driver: Mutex::new(driver),
                accepting: AtomicBool::new(true),
                #[cfg(feature = "test-support")]
                execute_pause: Mutex::new(None),
            }
        })
    }

    /// Builds one upstream worker bound to a single graph's lifetime.
    ///
    /// [`Worker::from_session_builder`] creates a fresh task cache per call, so
    /// each graph gets its own. That is the whole point: upstream's cache holds
    /// decoded stage plans, those plans own the worker connections that charge
    /// the graph's memory envelope, and a cache shared across graphs would keep
    /// one graph's envelope charged until an unrelated idle timeout expired.
    fn build_worker(&self) -> Worker {
        Worker::from_session_builder(AnalyticalSessionBuilder::new(
            Arc::clone(self.supervisor.registry()),
            Arc::clone(&self.egress),
            Arc::clone(&self.objects),
        ))
    }

    /// Begins one authorized stage message's CPU work on this node: Bifrost
    /// work of `graph`'s verified tenant on the shared CPU lanes. The
    /// operation keeps the work counted as demand while it lives; callers
    /// poll on the lanes and hold none between polls.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryPeerSecurity`] when this node recorded no
    /// verified identity for `graph`, and [`BifrostError::Internal`] when the
    /// identity lock is poisoned.
    pub(crate) fn stage_work(
        &self,
        graph: AnalyticalGraphKey,
    ) -> Result<
        (
            wyrd_runtime::resources::CpuLanes,
            wyrd_runtime::resources::Operation,
        ),
        BifrostError,
    > {
        let tenant = self
            .egress
            .tenant(graph)?
            .ok_or(BifrostError::QueryPeerSecurity)?;
        let operation = self.workloads.begin(
            wyrd_runtime::resources::Workload::Bifrost,
            Some(tenant),
            None,
        );
        Ok((self.workloads.lanes().clone(), operation))
    }

    /// Returns the upstream worker that must serve one graph's stage operation.
    ///
    /// `None` means the graph is not live here, or has already settled and
    /// dropped its cache. Either way no stage operation may enter it, which is
    /// what keeps a settled graph from being re-populated by a late message.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned.
    pub fn graph_worker(&self, graph: &AnalyticalGraphKey) -> Result<Option<Worker>, BifrostError> {
        let graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        match graphs.get(graph) {
            Some(AnalyticalGraphEntry::Active { lease, .. }) => lease.worker(),
            Some(AnalyticalGraphEntry::Draining { .. }) | None => Ok(None),
        }
    }

    /// Authorizes one governed stage message and admits the work it names.
    ///
    /// `framed_message` is the complete encoded gRPC message — five-byte prefix
    /// included — exactly as it arrived on the wire. It is the digest input and
    /// nothing else: it is not decoded here, and it does not establish peer
    /// identity, which the mTLS cluster identity of the peer plane already did.
    ///
    /// Everything downstream depends on this returning first. Nothing decodes a
    /// plan, consults the task cache, constructs a provider, admits a resource,
    /// or issues storage I/O until both the server authority and the graph's own
    /// retained binding have accepted the message. The first authorized message
    /// naming a graph — `SetPlan` or `ExecuteTask`, in either order — activates
    /// it: the reservation's envelope becomes a bounded runtime, the graph
    /// registers with the supervisor, and only then is one lease published.
    /// Every equivalent later or concurrent message reuses that exact lease.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryPeerSecurity`] for every authorization,
    /// identity, or binding failure,
    /// [`BifrostError::QueryAdmissionRejected`] when this follower cannot admit
    /// the graph's envelope, and [`BifrostError::QueryExecutionFailed`] when the
    /// named graph is already draining.
    #[tracing::instrument(
        name = "bifrost.oracle.analytical.stage",
        skip_all,
        fields(
            operation = operation.telemetry().as_str(),
            node_id = %self.node_id.as_uuid(),
            outcome = tracing::field::Empty
        )
    )]
    pub async fn authorize_stage_message(
        &self,
        operation: StageOperationV1,
        headers: &HeaderMap,
        framed_message: &[u8],
        now: DateTime<Utc>,
    ) -> Result<AnalyticalAttemptKey, BifrostError> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(BifrostError::QueryAdmissionRejected);
        }
        let identity =
            StageWireIdentity::read(headers).map_err(|_| BifrostError::QueryPeerSecurity)?;
        let context = read_context(headers).map_err(|_| BifrostError::QueryPeerSecurity)?;
        let binding = identity.to_binding(operation, self.node_id, self.oracle_fence);
        let authorized = self
            .authority
            .authorize_stage(&context, &binding, framed_message, now)
            .await
            .map_err(|error| {
                tracing::warn!(
                    operation = ?operation,
                    error = %error,
                    "Oracle analytical stage authority refused a stage message"
                );
                BifrostError::QueryPeerSecurity
            })?;
        let key = attempt_key(&authorized)?;
        let request = graph_lease_request(&authorized, key.graph())?;
        // Before anything is decoded, cached, resolved, or read: either this
        // message activates the graph under one serialized transaction, or the
        // graph's already-fixed authority accepts it unchanged.
        let lease = self.activate_or_reuse(key.graph(), &request, &authorized)?;
        // Recorded from the verified claims, after the graph accepted them, so a
        // stage that this node runs in the middle of a deeper graph can sign its
        // own outbound pulls with exactly the authority it was granted.
        self.egress.record(key.graph(), &authorized)?;
        match operation {
            StageOperationV1::SetPlan => {
                lease.admit_attempt(key)?;
                record_stage_operation(AnalyticalStageOperation::SetPlan);
            }
            StageOperationV1::ExecuteTask => {
                // Graph activation, not attempt admission. Upstream sends its
                // plan on a spawned coordinator-channel task and lets
                // `Worker::execute_task` wait for that plan to arrive, so an
                // `ExecuteTask` legitimately reaches this follower before the
                // `SetPlan` that names the same graph. Requiring the graph to
                // already exist would turn upstream's documented ordering
                // tolerance into a refusal race; the attempt guard still waits
                // for `SetPlan`, which is the message that actually names one.
                record_stage_operation(AnalyticalStageOperation::ExecuteTask);
                // The lease is active and nothing has been read yet: exactly
                // the window a peer-loss journey needs to observe.
                #[cfg(feature = "test-support")]
                if let Some(pause) = self
                    .execute_pause
                    .lock()
                    .ok()
                    .and_then(|pause| pause.as_ref().map(Arc::clone))
                {
                    pause.hold().await;
                }
            }
        }
        tracing::Span::current().record("outcome", "authorized");
        Ok(key)
    }

    /// Arms the one-shot `ExecuteTask` pause used by peer-loss journeys.
    #[cfg(feature = "test-support")]
    pub fn bind_execute_pause_for_test(&self, pause: Arc<AnalyticalExecutePause>) {
        if let Ok(mut current) = self.execute_pause.lock() {
            *current = Some(pause);
        }
    }

    /// Activates one graph exactly once, or reuses the lease already published.
    ///
    /// The graph mutex is the single serialization point, and activation is
    /// synchronous beneath it, which is what makes "first message wins" true
    /// regardless of arrival order: a concurrent duplicate either finds the
    /// published lease or waits for the mutex and then finds it. Nothing is
    /// published until the runtime, the supervisor registration, and the lease
    /// itself have all succeeded; any failure hands the envelope back to its
    /// grant while the leader's stream is still open, so a serialized waiter
    /// may still activate it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when the reservation
    /// cannot be activated or a runtime cannot be built,
    /// [`BifrostError::QueryPeerSecurity`] when the message does not match the
    /// live graph's fixed authority, [`BifrostError::QueryExecutionFailed`] when
    /// the graph is draining, and [`BifrostError::Internal`] on a poisoned lock.
    fn activate_or_reuse(
        &self,
        graph: AnalyticalGraphKey,
        request: &GraphLeaseRequest,
        authorized: &AuthorizedStage,
    ) -> Result<Arc<GraphLease>, BifrostError> {
        let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        match graphs.get(&graph) {
            Some(AnalyticalGraphEntry::Active { lease, .. }) => {
                if !lease.binding().matches(request) {
                    return Err(BifrostError::QueryPeerSecurity);
                }
                lease.binding().authorize(authorized)?;
                return Ok(Arc::clone(lease));
            }
            Some(AnalyticalGraphEntry::Draining { .. }) => {
                return Err(BifrostError::QueryExecutionFailed);
            }
            None => {}
        }
        let activation = self
            .reservations
            .begin_graph_activation(request)
            .map_err(|_| BifrostError::QueryAdmissionRejected)?;
        let lease = match self.publish(graph, activation, request, authorized) {
            Ok(lease) => lease,
            Err((activation, error)) => {
                activation.rollback();
                return Err(error);
            }
        };
        graphs.insert(
            graph,
            AnalyticalGraphEntry::Active {
                lease: Arc::clone(&lease),
                open_connections: 0,
            },
        );
        // The driver watches deadlines from this map, so it has to learn that
        // the map changed. A full queue already means the driver has unread
        // commands and will rescan, so it is not a lost signal; a closed queue
        // means nothing will ever observe this graph again, and publishing an
        // active lease no owner can end is worse than refusing the stage.
        if self.offer_settlement(GraphSettlementCommand::Wake)
            == Err(SettlementQueueRefusal::Closed)
        {
            graphs.insert(
                graph,
                AnalyticalGraphEntry::Draining {
                    lease,
                    settlement_failure: Some(SettlementQueueRefusal::Closed.detail()),
                },
            );
            return Err(BifrostError::QueryExecutionFailed);
        }
        Ok(lease)
    }

    /// Performs every fallible activation step and builds the graph's lease.
    ///
    /// Split out so the failure type carries the reservation back to the caller:
    /// the retained binding and the supervisor registration are each
    /// recoverable, and the activation is only spent when both have succeeded.
    /// The graph's runtime is the one its reserved envelope was issued with.
    ///
    /// # Errors
    ///
    /// Returns the untouched activation with the failure that stopped it, so
    /// the caller can hand the envelope back to its still-open grant.
    fn publish(
        &self,
        graph: AnalyticalGraphKey,
        activation: PendingGraphActivation,
        request: &GraphLeaseRequest,
        authorized: &AuthorizedStage,
    ) -> Result<Arc<GraphLease>, (Box<PendingGraphActivation>, BifrostError)> {
        let binding = match GraphLeaseBinding::activate(&activation, request, authorized) {
            Ok(binding) => binding,
            Err(error) => return Err((Box::new(activation), error)),
        };
        if let Err(error) = binding.authorize(authorized) {
            return Err((Box::new(activation), error));
        }
        let runtime = activation.envelope().execution().clone();
        let grant_closed = activation.closed();
        let supervisor = Arc::clone(&self.supervisor);
        let registered = runtime.clone();
        let guard = activation
            .commit(move |resources| supervisor.register_graph(graph, resources, registered))?;
        Ok(Arc::new(GraphLease {
            binding,
            graph,
            supervisor: Arc::clone(&self.supervisor),
            egress: Arc::clone(&self.egress),
            guard: Mutex::new(Some(guard)),
            // The graph's own token, not a fresh child: the leader session that
            // opens this graph's outbound exchanges binds to the same one, so
            // settling the graph ends them.
            cancel: match self.supervisor.graph_cancellation(graph) {
                Ok(Some(cancel)) => cancel,
                Ok(None) | Err(_) => self.supervisor.root_cancellation().child_token(),
            },
            grant_closed,
            attempts: Mutex::new(HashMap::new()),
            settled: AtomicBool::new(false),
            worker: Mutex::new(Some(self.build_worker())),
        }))
    }

    /// Settles one attempt and settles its graph once nothing else holds it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned,
    /// [`BifrostError::QueryExecutionFailed`] when `key` names no live graph or
    /// attempt, and the settlement failure when the graph could not be released.
    pub fn finish_attempt(
        &self,
        key: AnalyticalAttemptKey,
        outcome: AnalyticalAttemptOutcome,
    ) -> Result<(), BifrostError> {
        let lease = {
            let graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
            match graphs.get(&key.graph()) {
                Some(
                    AnalyticalGraphEntry::Active { lease, .. }
                    | AnalyticalGraphEntry::Draining { lease, .. },
                ) => Arc::clone(lease),
                None => return Err(BifrostError::QueryExecutionFailed),
            }
        };
        lease.finish_attempt(key, outcome)?;
        self.settle_if_idle(key.graph(), outcome)
    }

    /// Settles one graph inline when no attempt and no connection holds it.
    ///
    /// This is the normal terminal path. It uses the same explicit settlement
    /// the caller-drop driver and shutdown use, and it removes the graph only
    /// when that settlement actually succeeded.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on a poisoned lock and the settlement
    /// failure when cleanup did not complete.
    fn settle_if_idle(
        &self,
        graph: AnalyticalGraphKey,
        outcome: AnalyticalAttemptOutcome,
    ) -> Result<(), BifrostError> {
        let lease = {
            let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
            let Some(AnalyticalGraphEntry::Active {
                lease,
                open_connections,
            }) = graphs.get(&graph)
            else {
                return Ok(());
            };
            if *open_connections > 0 || lease.live_attempts()? > 0 {
                return Ok(());
            }
            let lease = Arc::clone(lease);
            graphs.insert(
                graph,
                AnalyticalGraphEntry::Draining {
                    lease: Arc::clone(&lease),
                    settlement_failure: None,
                },
            );
            lease
        };
        let settled = lease.settle(outcome);
        self.record_settlement(graph, &settled);
        settled
    }

    /// Records what settlement did to one graph's entry.
    ///
    /// Success is the only thing that removes a graph. A failure keeps every
    /// owner and stores the reason, so readiness and shutdown can both see it.
    pub(super) fn record_settlement(
        &self,
        graph: AnalyticalGraphKey,
        settled: &Result<(), BifrostError>,
    ) {
        let Ok(mut graphs) = self.graphs.lock() else {
            return;
        };
        match settled {
            Ok(()) => {
                graphs.remove(&graph);
            }
            Err(error) => {
                if let Some(AnalyticalGraphEntry::Draining {
                    settlement_failure, ..
                }) = graphs.get_mut(&graph)
                {
                    *settlement_failure = Some(error.to_string());
                }
            }
        }
    }

    /// Retains this graph for as long as one coordinator call stays open.
    ///
    /// The returned lease is meant to be carried by the call's own request
    /// body, so the follower's ownership ends exactly when the coordinator's
    /// connection does. Nested calls for the same graph share one release. The
    /// lease also carries the graph's cancellation, so settling the graph ends
    /// that body and, with it, everything upstream keeps for the call.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the graph lock is poisoned and
    /// [`BifrostError::QueryExecutionFailed`] when the graph is not live.
    pub fn retain_connection(
        self: &Arc<Self>,
        graph: AnalyticalGraphKey,
    ) -> Result<AnalyticalConnectionLease, BifrostError> {
        let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        let Some(AnalyticalGraphEntry::Active {
            lease,
            open_connections,
        }) = graphs.get_mut(&graph)
        else {
            return Err(BifrostError::QueryExecutionFailed);
        };
        *open_connections += 1;
        Ok(AnalyticalConnectionLease {
            ingress: Arc::clone(self),
            graph,
            cancel: lease.cancel.clone(),
        })
    }

    /// Closes one coordinator connection and signals settlement at zero.
    ///
    /// Deliberately synchronous and non-blocking: it is called from a `Drop`.
    /// The transition from one open connection to zero happens under the same
    /// graph mutex activation uses, so exactly one caller ever wins it, and the
    /// asynchronous work it implies is handed to the ingress's own driver rather
    /// than to a detached task nothing joins.
    ///
    /// A queue that is full or already closed is recorded as a cleanup failure
    /// on the retained graph. It never falls back to a spawn, to synchronous
    /// cleanup, to a release, or to a successful terminal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the graph lock is poisoned.
    pub(super) fn close_connection(&self, graph: AnalyticalGraphKey) -> Result<(), BifrostError> {
        let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        let Some(AnalyticalGraphEntry::Active {
            open_connections, ..
        }) = graphs.get_mut(&graph)
        else {
            return Ok(());
        };
        *open_connections = open_connections.saturating_sub(1);
        if *open_connections > 0 {
            return Ok(());
        }
        self.begin_draining(&mut graphs, graph, AnalyticalAttemptOutcome::Cancelled);
        Ok(())
    }

    /// Moves one live graph to draining and hands it to the settlement driver.
    ///
    /// Called only while the graph mutex is held, which is what makes the
    /// transition happen exactly once: a second path arriving later observes
    /// `Draining` and neither settles nor enqueues the graph again.
    fn begin_draining(
        &self,
        graphs: &mut HashMap<AnalyticalGraphKey, AnalyticalGraphEntry>,
        graph: AnalyticalGraphKey,
        outcome: AnalyticalAttemptOutcome,
    ) {
        let Some(settlement) = Self::begin_draining_locked(graphs, graph, outcome) else {
            return;
        };
        let Err(refusal) = self.offer_settlement(GraphSettlementCommand::Settle(settlement)) else {
            return;
        };
        if let Some(AnalyticalGraphEntry::Draining {
            settlement_failure, ..
        }) = graphs.get_mut(&graph)
        {
            *settlement_failure = Some(refusal.detail());
        }
    }

    /// Moves one active graph to draining and names the settlement it needs.
    ///
    /// Returns `None` when `graph` is not active here, which is what makes a
    /// second path arriving later a no-op rather than a second settlement. The
    /// entry is replaced rather than removed, so a graph already draining keeps
    /// every owner and every recorded failure it had.
    fn begin_draining_locked(
        graphs: &mut HashMap<AnalyticalGraphKey, AnalyticalGraphEntry>,
        graph: AnalyticalGraphKey,
        outcome: AnalyticalAttemptOutcome,
    ) -> Option<GraphSettlement> {
        let Some(AnalyticalGraphEntry::Active { lease, .. }) = graphs.get(&graph) else {
            return None;
        };
        let lease = Arc::clone(lease);
        graphs.insert(
            graph,
            AnalyticalGraphEntry::Draining {
                lease: Arc::clone(&lease),
                settlement_failure: None,
            },
        );
        Some(GraphSettlement {
            graph,
            lease,
            outcome,
        })
    }

    /// Offers one command to the bounded settlement queue without blocking.
    ///
    /// Returns the refusal rather than a rendered reason so each caller applies
    /// its own policy: a settlement the queue cannot take is a cleanup failure,
    /// while a wake the queue cannot take is already implied by the commands
    /// that filled it.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementQueueRefusal::Full`] when every slot is taken and
    /// [`SettlementQueueRefusal::Closed`] when the queue is closed, taken by
    /// shutdown, or unreadable.
    fn offer_settlement(
        &self,
        command: GraphSettlementCommand,
    ) -> Result<(), SettlementQueueRefusal> {
        let sender = self
            .settlement
            .lock()
            .map_err(|_| SettlementQueueRefusal::Closed)?
            .clone()
            .ok_or(SettlementQueueRefusal::Closed)?;
        sender.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => SettlementQueueRefusal::Full,
            mpsc::error::TrySendError::Closed(_) => SettlementQueueRefusal::Closed,
        })
    }

    /// Moves every graph past its signed deadline, or whose leader grant stream
    /// has ended, to draining, and reports the next deadline still to watch.
    ///
    /// One pass under one lock so the settlements the driver takes and the
    /// timer it then waits on describe the same instant. The returned
    /// settlements are handed straight to the driver's own concurrent set
    /// rather than through the queue, because the driver is already the caller.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the graph lock is poisoned.
    fn expire_due_graphs(
        &self,
        now: DateTime<Utc>,
    ) -> Result<(Vec<GraphSettlement>, Option<i64>), BifrostError> {
        let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        let now_ms = now.timestamp_millis();
        // ponytail: linear scan of the whole graph map, which
        // `ReservationRegistry::max_concurrent_graphs()` already bounds to this
        // node's admitted graph count; a deadline-ordered priority queue is the
        // upgrade only if profiling ever shows this scan mattering.
        let due = graphs
            .iter()
            .filter_map(|(graph, entry)| match entry {
                AnalyticalGraphEntry::Active { lease, .. } => {
                    (lease.binding().absolute_deadline_ms() <= now_ms
                        || lease.grant_closed.is_cancelled())
                    .then_some(*graph)
                }
                AnalyticalGraphEntry::Draining { .. } => None,
            })
            .collect::<Vec<_>>();
        let settlements = due
            .into_iter()
            .filter_map(|graph| {
                Self::begin_draining_locked(&mut graphs, graph, AnalyticalAttemptOutcome::Cancelled)
            })
            .collect::<Vec<_>>();
        let next = graphs
            .values()
            .filter_map(|entry| match entry {
                AnalyticalGraphEntry::Active { lease, .. } => {
                    Some(lease.binding().absolute_deadline_ms())
                }
                AnalyticalGraphEntry::Draining { .. } => None,
            })
            .min();
        Ok((settlements, next))
    }

    /// Returns how many commands the bounded settlement queue can hold.
    ///
    /// Test-only. The queue's size is the property that keeps a valid
    /// settlement from being retained as a queue-full cleanup failure, and it
    /// is deliberately derived rather than configured, so the only way to
    /// assert it is to read it back.
    #[cfg(test)]
    pub(super) fn settlement_capacity(&self) -> usize {
        self.settlement
            .lock()
            .ok()
            .and_then(|settlement| settlement.as_ref().map(mpsc::Sender::max_capacity))
            .unwrap_or_default()
    }

    /// Returns the published lease for one graph, for identity assertions.
    ///
    /// Test-only. Exactly-once activation is only observable by comparing the
    /// owner two callers received, and that owner is deliberately not part of
    /// the production surface.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the graph lock is poisoned.
    #[cfg(test)]
    pub(super) fn published(
        &self,
        graph: AnalyticalGraphKey,
    ) -> Result<Arc<GraphLease>, BifrostError> {
        let graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        match graphs.get(&graph) {
            Some(
                AnalyticalGraphEntry::Active { lease, .. }
                | AnalyticalGraphEntry::Draining { lease, .. },
            ) => Ok(Arc::clone(lease)),
            None => Err(BifrostError::QueryExecutionFailed),
        }
    }

    /// Reports what this follower still owns without releasing any of it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned.
    pub fn live(&self) -> Result<AnalyticalLiveOwnership, BifrostError> {
        let graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
        let mut attempts = 0;
        let mut cleanup_failures = 0;
        for entry in graphs.values() {
            match entry {
                AnalyticalGraphEntry::Active { lease, .. } => attempts += lease.live_attempts()?,
                AnalyticalGraphEntry::Draining {
                    lease,
                    settlement_failure,
                } => {
                    attempts += lease.live_attempts()?;
                    if settlement_failure.is_some() {
                        cleanup_failures += 1;
                    }
                }
            }
        }
        Ok(AnalyticalLiveOwnership {
            attempts,
            graphs: graphs.len(),
            cleanup_failures,
        })
    }

    /// Closes admission, settles every remaining graph, and joins the driver.
    ///
    /// The order matters and is the whole contract: stop admitting, move every
    /// live graph to draining and offer it to the queue, close the queue so the
    /// driver finishes, join the driver so no settlement outlives this call, and
    /// only then look at what is still retained. Anything left is a cleanup
    /// failure that stayed owned rather than being forgotten.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when an ownership lock is poisoned.
    pub async fn shutdown(&self) -> Result<AnalyticalSupervisorInspection, BifrostError> {
        self.accepting.store(false, Ordering::Release);
        {
            let mut graphs = self.graphs.lock().map_err(|_| poisoned_ingress())?;
            let live = graphs
                .iter()
                .filter_map(|(graph, entry)| {
                    matches!(entry, AnalyticalGraphEntry::Active { .. }).then_some(*graph)
                })
                .collect::<Vec<_>>();
            for graph in live {
                self.begin_draining(&mut graphs, graph, AnalyticalAttemptOutcome::Cancelled);
            }
        }
        drop(
            self.settlement
                .lock()
                .map_err(|_| poisoned_ingress())?
                .take(),
        );
        let driver = self.driver.lock().map_err(|_| poisoned_ingress())?.take();
        if let Some(driver) = driver
            && let Err(error) = driver.await
        {
            tracing::warn!(
                error = %error,
                "Oracle analytical settlement driver did not join cleanly"
            );
        }
        let retained = self.live()?;
        if !retained.is_clean() {
            tracing::warn!(
                graphs = retained.graphs,
                attempts = retained.attempts,
                cleanup_failures = retained.cleanup_failures,
                "Oracle analytical follower shutdown retains unsettled graph ownership"
            );
        }
        self.supervisor.shutdown()
    }
}
