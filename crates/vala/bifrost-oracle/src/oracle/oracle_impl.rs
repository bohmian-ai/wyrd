pub use admission::OracleShutdownReport;

impl Oracle {
    /// Install or clear the request-keyed post-pin pause, releasing any old hold.
    ///
    /// # Errors
    /// Returns an internal error when the test synchronization lock is poisoned.
    #[cfg(feature = "test-support")]
    pub fn bind_preparation_pause_for_test(
        &self,
        pause: Option<Arc<OraclePreparationPause>>,
    ) -> Result<(), BifrostError> {
        let mut current = self
            .preparation_pause
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle preparation pause lock is poisoned".to_owned(),
            })?;
        if let Some(previous) = current.take() {
            previous.release();
        }
        *current = pause;
        Ok(())
    }

    /// Reports whether the injected process shutdown token reached the engine.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn process_shutdown_observed_for_test(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// Injects a private Scribe discovery outage for test-tier journeys.
    #[cfg(feature = "test-support")]
    pub fn set_tail_discovery_unavailable_for_test(&self, unavailable: bool) {
        if let Some(discovery) = &self.tail_discovery {
            discovery.set_unavailable_for_test(unavailable);
        }
    }

    /// Arms one refusal of the pinned distributed physical build.
    ///
    /// The refusal is checked immediately before the second
    /// `create_physical_plan` call and returns the same mapped planning error
    /// that call would have returned. It neither replaces nor wraps the pinned
    /// planner, so an armed flag that is still armed afterwards proves the
    /// pinned planner was never reached.
    #[cfg(feature = "test-support")]
    pub fn fail_next_analytical_plan_for_test(&self) {
        self.fail_next_analytical_plan
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Consumes an armed one-shot distributed-planning refusal, if any.
    ///
    /// Compiled only with `test-support`; production planning has no refusal.
    #[cfg(feature = "test-support")]
    fn take_analytical_plan_failure(&self) -> bool {
        self.fail_next_analytical_plan
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Loses the next requested profile's history recording while the query
    /// and its terminal profile complete unchanged.
    #[cfg(feature = "test-support")]
    pub fn lose_next_profile_recording_for_test(&self) {
        self.lose_next_profile_recording
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Constructs a retained Oracle owner from explicit dependency handles.
    ///
    /// # Errors
    /// Returns [`BifrostError::Internal`] when the configured SQL floor is zero.
    pub fn new(config: OracleBuildConfig) -> Result<Self, BifrostError> {
        validate_oracle_config(config.config)?;
        #[cfg(feature = "test-support")]
        let lose_next_profile_recording = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let planner = OraclePlanner::new(config.config)
            .with_metadata_resources(config.memory.resources.metadata());
        OracleTelemetry::register();
        telemetry::install_query_span_propagation();
        let cluster = Arc::clone(&config.cluster);
        let running_queries = Arc::new(RunningQueryRegistry::new());
        let admission = Arc::new(OracleAdmission::with_config(
            config.local_role,
            !cluster.snapshot().live_oracles().is_empty(),
            admission::OracleAdmissionConfig::from(&config.config),
            config.memory.resources.clone(),
        )?);
        admission.refresh(&cluster.snapshot());
        let shutdown = config.shutdown;
        let ready = Arc::new(AtomicBool::new(false));
        let (maintenance, startup_result) =
            OracleAdmission::start_maintenance(shutdown.clone(), Arc::clone(&ready))?;
        let fragment_dispatcher = config.peer_transports.as_ref().map(|transports| {
            Arc::new(dispatcher::FragmentDispatcher::new(Arc::clone(transports)))
        });
        // Both owners are required together: the authority proves a stage
        // operation, and the peer identity is the only way to deliver one.
        let analytical =
            config
                .stage_authority
                .zip(config.peer_tls)
                .map(|(authority, peer_tls)| {
                    compose_analytical_handle(AnalyticalCompositionInputs {
                        authority,
                        peer_tls,
                        node_id: admission.local_role.key.node_id,
                        fence: admission.local_role.fencing_token,
                        reservations: Arc::clone(&config.reservations),
                        peer_transports: config.peer_transports.as_ref().map(Arc::clone),
                        objects: Arc::clone(config.catalog.objects()),
                        file_scan_bytes_per_task: config.config.file_scan_bytes_per_task,
                        workloads: config.memory.resources.workloads().clone(),
                    })
                });
        Ok(Self {
            planner,
            admission,
            cluster,
            reservations: Arc::clone(&config.reservations),
            running_queries,
            catalog: config.catalog,
            vala: config.vala,
            resources: config.memory.resources,
            tail_discovery: config.tail_discovery,
            #[cfg(feature = "test-support")]
            fail_next_analytical_plan: std::sync::atomic::AtomicBool::new(false),
            audit: config.audit,
            #[cfg(feature = "test-support")]
            profiles: {
                let recorder = config.profiles;
                let lose = Arc::clone(&lose_next_profile_recording);
                Arc::new(move |tenant, attribution, profile| {
                    if !lose.swap(false, std::sync::atomic::Ordering::AcqRel) {
                        recorder(tenant, attribution, profile);
                    }
                })
            },
            #[cfg(not(feature = "test-support"))]
            profiles: config.profiles,
            #[cfg(feature = "test-support")]
            lose_next_profile_recording,
            fragment_dispatcher,
            analytical,
            shutdown,
            ready,
            startup_result: Mutex::new(Some(startup_result)),
            maintenance: Mutex::new(Some(maintenance)),
            #[cfg(feature = "test-support")]
            preparation_pause: Mutex::new(None),
        })
    }

    /// Borrows the one process-local registry used by execution and lifecycle controls.
    #[must_use]
    pub fn running_queries(&self) -> &Arc<RunningQueryRegistry> {
        &self.running_queries
    }

    /// Returns the production distributed fragment dispatcher when configured.
    #[must_use]
    pub fn fragment_dispatcher(&self) -> Option<Arc<dispatcher::FragmentDispatcher>> {
        self.fragment_dispatcher.as_ref().map(Arc::clone)
    }

    /// Returns this node's Analytical follower ingress, when composed.
    ///
    /// The server mounts the upstream worker service behind
    /// [`AnalyticalStageAuthLayer`] over this owner. It is `None` on a
    /// deployment that supplied no stage authority, in which case no worker
    /// service is mounted at all and the node cannot serve stage operations.
    ///
    /// [`AnalyticalStageAuthLayer`]: analytical_transport::AnalyticalStageAuthLayer
    #[must_use]
    pub fn analytical_worker(&self) -> Option<Arc<analytical::AnalyticalStageIngress>> {
        self.analytical
            .as_ref()
            .map(|handle| Arc::clone(handle.worker()))
    }

    /// Returns this node's Analytical execution handle, when composed.
    ///
    /// Nothing in the query path calls this. It exists so test-support can
    /// drive the distributed path that production routing never selects.
    #[must_use]
    #[cfg(feature = "test-support")]
    pub fn analytical_execution(&self) -> Option<&Arc<analytical::AnalyticalExecutionHandle>> {
        self.analytical.as_ref()
    }

    /// Starts a query through the retained owner.
    ///
    /// # Errors
    ///
    /// Returns stable query, catalog, admission, visibility, audit, timeout, or
    /// execution errors before any public frame is returned.
    pub async fn query_sql(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError> {
        let deadline_ms = self.capture_query_deadline(&request)?;
        self.query_sql_with_deadline(context, request, deadline_ms)
            .await
    }

    /// Execute a trusted server-internal query carrying verified ingress time.
    /// Authentication and request/fence validation belong to the calling server.
    ///
    /// # Errors
    /// Returns the same preparation and execution failures as [`Self::query_sql`].
    pub async fn query_sql_with_deadline(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        absolute_deadline_ms: i64,
    ) -> Result<OracleQueryStream, BifrostError> {
        let (request, parsed) = self
            .parse_query(&context, request, absolute_deadline_ms)
            .await?;
        self.query_parsed_with_deadline(context, request, parsed, absolute_deadline_ms)
            .await
    }

    /// Validates and parses one request on a process CPU lane, off the
    /// calling async worker, inside its already-captured deadline.
    ///
    /// An ingress that selects this Oracle in its own process parses here and
    /// hands the result to [`Self::query_parsed_with_deadline`], so the
    /// request is parsed once.
    ///
    /// # Errors
    /// Returns invalid SQL for floor violations and a query timeout when the
    /// deadline passes first; see [`OraclePlanner::parse_query`].
    pub async fn parse_query(
        &self,
        context: &AuthorizedQueryContext,
        request: BifrostQueryRequest,
        absolute_deadline_ms: i64,
    ) -> Result<(BifrostQueryRequest, ParsedQuery), BifrostError> {
        let deadline = DateTime::from_timestamp_millis(absolute_deadline_ms)
            .ok_or(BifrostError::QueryTimeout)
            .and_then(instant_deadline)?;
        self.planner
            .parse_query(
                self.resources.workloads(),
                context.data_tenant_id,
                request,
                deadline,
            )
            .await
    }

    /// Executes a trusted server-internal query from the one parse of its
    /// request, under the verified ingress deadline.
    ///
    /// `parsed` must be the parse of `request`; the caller that parsed it
    /// keeps the two together.
    ///
    /// # Errors
    /// Returns the same preparation and execution failures as [`Self::query_sql`].
    pub async fn query_parsed_with_deadline(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        parsed: ParsedQuery,
        absolute_deadline_ms: i64,
    ) -> Result<OracleQueryStream, BifrostError> {
        let (roster, planned) = self
            .prepare_query_attempt(&context, parsed, absolute_deadline_ms, request.profile)
            .await?;
        self.run_sql_query(context, request, roster, planned).await
    }

    /// Capture a direct-entry query budget once before any preparation IO.
    ///
    /// # Errors
    /// Returns query timeout if the configured duration cannot form an instant.
    fn capture_query_deadline(&self, request: &BifrostQueryRequest) -> Result<i64, BifrostError> {
        let duration = self.planner.request_deadline(request.deadline_ms);
        let duration =
            chrono::Duration::from_std(duration).map_err(|_| BifrostError::QueryTimeout)?;
        Utc::now()
            .checked_add_signed(duration)
            .map(|deadline| deadline.timestamp_millis())
            .ok_or(BifrostError::QueryTimeout)
    }

    /// Borrows this node's own root-derived Oracle resource capability.
    ///
    /// A physical baseline has to state the grant its query will actually run
    /// under before it runs, and the grant is derived from the live process
    /// resource plan rather than from a constant. Acquiring one envelope from
    /// this capability and reading its grant is the only way to observe the
    /// same arithmetic admission will apply.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub const fn role_resources(&self) -> &OracleResources {
        &self.resources
    }

    /// Returns this node's process-owned Oracle spill directory.
    ///
    /// Terminal-cleanup and qualified-spill evidence needs to assert that an
    /// attempt's temporary files landed inside the node's own disposable child
    /// and nowhere else, which is only checkable against this root. `None`
    /// when this node was composed without a scratch root and cannot spill.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn analytical_spill_root(&self) -> Option<&std::path::Path> {
        self.resources.spill_path()
    }

    /// Leases one Analytical attempt without executing anything.
    ///
    /// Runs production's own preparation, single build, classification, and
    /// admission, then leases the session the distributed plan would execute
    /// through. Nothing runs, so a caller receives an attempt at rest — which is
    /// what makes the fencing and spill orderings observable without racing an
    /// executing graph.
    ///
    /// # Errors
    ///
    /// Returns the same stable query, catalog, visibility, and admission errors
    /// as [`Self::query_sql`], plus [`BifrostError::OracleRoleUnavailable`]
    /// when the statement does not classify as Analytical on this node.
    #[cfg(feature = "test-support")]
    pub async fn lease_analytical_attempt(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<
        (
            datafusion::prelude::SessionContext,
            analytical::AnalyticalAttemptOwnership,
        ),
        BifrostError,
    > {
        let deadline_ms = self.capture_query_deadline(&request)?;
        let (request, parsed) = self.parse_query(&context, request, deadline_ms).await?;
        let (roster, prepared) = self
            .prepare_query_attempt(&context, parsed, deadline_ms, request.profile)
            .await?;
        let deadline = instant_deadline(roster.deadline())?;
        let ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        } = self
            .classify_one_build(ClassifyInput {
                context: &context,
                request: &request,
                deadline,
                roster,
                prepared,
                query_telemetry: &mut None,
            })
            .await?;
        let (Some(handle), Some(attempt)) = (self.analytical.as_ref(), attempt) else {
            return Err(BifrostError::OracleRoleUnavailable);
        };
        let (mut admitted, running_query) = self
            .admit_built_attempt(
                &context,
                &planned,
                &participant_cut,
                (query_class, retained.config.target_partitions()),
                deadline,
            )
            .await?;
        let (session, ownership) = handle.lease_session(analytical::AnalyticalLeaseInputs {
            attempt: &attempt,
            cut: &participant_cut,
            context: &context,
            admitted: &mut admitted,
            config: retained.config,
            deadline: tokio::time::Instant::from_std(deadline),
        })?;
        if handle
            .retain_running_query(ownership.key().graph(), running_query)
            .is_err()
            || ownership.retain_admission(admitted).is_err()
        {
            tracing::error!(
                public_query_id = %attempt.public_query_id,
                "Oracle analytical graph refused this query's owners"
            );
        }
        Ok((session, ownership))
    }

    /// Reports this node's graph-lease activations and the leases it still holds.
    ///
    /// Integration-only observable. A distributed plan must charge one envelope
    /// per follower no matter how many stage messages address it, and must
    /// return to zero live leases on every terminal path; neither is visible
    /// from outside the process any other way.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn graph_lease_counts(&self) -> (u64, usize) {
        (
            self.reservations.graph_leases_activated_total(),
            self.analytical
                .as_ref()
                .and_then(|handle| handle.worker().live().ok())
                .map_or(0, |live| live.graphs),
        )
    }

    /// Freezes the class-neutral leader roster and immutable cut for one attempt.
    ///
    /// Returns the pinned plan alongside the roster so a local leader executes
    /// the catalog snapshot it already paid for instead of pinning twice. No
    /// class exists yet: the roster is finalized into a signed participant cut
    /// only once the physical root has been built.
    ///
    /// # Errors
    ///
    /// Returns the same stable validation, readiness, catalog, membership, and
    /// deadline errors as [`Self::query_sql`].
    async fn prepare_query_attempt(
        &self,
        context: &AuthorizedQueryContext,
        ParsedQuery {
            statement, tables, ..
        }: ParsedQuery,
        absolute_deadline_ms: i64,
        profiled: bool,
    ) -> Result<(OracleQueryAttemptRoster, PlannedSqlCut), BifrostError> {
        if !self.is_ready() {
            return Err(BifrostError::OracleRoleUnavailable);
        }
        let wall_deadline = DateTime::from_timestamp_millis(absolute_deadline_ms)
            .ok_or(BifrostError::QueryTimeout)?;
        let duration = wall_deadline
            .signed_duration_since(Utc::now())
            .to_std()
            .map_err(|_| BifrostError::QueryTimeout)?;
        if duration.is_zero() {
            return Err(BifrostError::QueryTimeout);
        }
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or(BifrostError::QueryTimeout)?;
        let attempt_id = QueryId::new(
            uuid::Uuid::parse_str(context.request_id.as_str())
                .map_err(|_| BifrostError::QueryExecutionFailed)?,
        );
        let (tables, access) = self.pinned_tables(context, tables)?;
        let snapshot = self.cluster.snapshot();
        let profile = profile::QueryProfile::for_attempt(
            profiled.then(|| context.request_id.clone()),
            Arc::clone(&self.profiles),
            context.data_tenant_id,
            query_attribution(context),
            context.trace_id.as_deref(),
            self.catalog.objects().storage(),
        );
        let planned = self
            .planner
            .pin_cut(
                context,
                (statement, &tables),
                access,
                deadline,
                &self.catalog,
                profile,
            )
            .await?;
        #[cfg(feature = "test-support")]
        let held = self
            .hold_preparation_pause(context, deadline, wall_deadline)
            .await;
        #[cfg(not(feature = "test-support"))]
        let held = Ok(());
        let roster = held.and_then(|()| {
            self.freeze_pinned_attempt(&snapshot, attempt_id, deadline, wall_deadline)
        })?;
        Ok((roster, planned))
    }

    /// Holds a pinned attempt at the test-support post-pin preparation pause.
    ///
    /// The pause is keyed by request identity and bounded by the attempt's
    /// own deadline, so a held query observes the same timeout it would
    /// without the pause. Production builds compile no pause.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when the deadline passes while
    /// held and [`BifrostError::Internal`] for a poisoned pause lock.
    #[cfg(feature = "test-support")]
    async fn hold_preparation_pause(
        &self,
        context: &AuthorizedQueryContext,
        deadline: Instant,
        wall_deadline: DateTime<Utc>,
    ) -> Result<(), BifrostError> {
        let pause = self
            .preparation_pause
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle preparation pause lock is poisoned".to_owned(),
            })?
            .clone();
        if let Some(pause) = pause {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                pause.hold(&context.request_id, wall_deadline.timestamp_millis()),
            )
            .await
            .map_err(|_| BifrostError::QueryTimeout)?;
        }
        Ok(())
    }

    /// Re-checks the deadline, then freezes the class-neutral roster for an
    /// already pinned attempt.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when either deadline has passed
    /// and the roster freeze's own refusal.
    fn freeze_pinned_attempt(
        &self,
        snapshot: &ClusterSnapshot,
        attempt_id: QueryId,
        deadline: Instant,
        wall_deadline: DateTime<Utc>,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        if Instant::now() >= deadline || Utc::now() >= wall_deadline {
            return Err(BifrostError::QueryTimeout);
        }
        self.freeze_roster(snapshot, attempt_id, wall_deadline)
    }

    /// Freezes one attempt roster led by this Oracle from a membership snapshot.
    ///
    /// The snapshot's own age is accepted, since it is the one this node is
    /// already routing with.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] for any freeze refusal:
    /// stale or conflicting membership, an absent leader, or an elapsed deadline.
    fn freeze_roster(
        &self,
        snapshot: &ClusterSnapshot,
        attempt_id: QueryId,
        wall_deadline: DateTime<Utc>,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        let now = Utc::now();
        let observed_age = now
            .signed_duration_since(snapshot.observed_at())
            .to_std()
            .unwrap_or_default();
        OracleQueryAttemptRoster::freeze(
            snapshot,
            attempt_id,
            self.admission.local_role.key.node_id,
            wall_deadline,
            now,
            observed_age.saturating_add(Duration::from_secs(1)),
        )
        .map_err(|_| BifrostError::OracleRoleUnavailable)
    }

    /// Runs one SQL query's single terminal attempt.
    ///
    /// Every public raw-SQL entry point converges here: the participant cut and
    /// class are already fixed, and this owner runs the sole attempt the query
    /// is allowed. A stale source, a planning failure, or an execution failure
    /// is terminal; nothing repins, rebuilds, or falls back, and the caller may
    /// only submit a new logical query. Gate attaches its own request lifecycle
    /// to the returned stream afterwards rather than through this path.
    ///
    /// # Errors
    /// Returns the same stable query, catalog, admission, visibility, audit,
    /// timeout, or execution errors as [`Self::query_sql`].
    #[tracing::instrument(
        name = "bifrost.oracle.query",
        skip_all,
        fields(
            request_id = %context.request_id,
            query_class = tracing::field::Empty,
            request_node_id = %self.admission.local_role.key.node_id.as_uuid(),
            leader_node_id = %self.admission.local_role.key.node_id.as_uuid(),
            search_role = "oracle"
        )
    )]
    async fn run_sql_query(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        roster: OracleQueryAttemptRoster,
        prepared: PlannedSqlCut,
    ) -> Result<OracleQueryStream, BifrostError> {
        if !self.is_ready() {
            return Err(BifrostError::OracleRoleUnavailable);
        }
        if roster.leader().node_id != self.admission.local_role.key.node_id
            || roster.leader().fencing_token != self.admission.local_role.fencing_token
            || roster.attempt_id().as_uuid().to_string() != context.request_id.as_str()
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        let deadline = instant_deadline(roster.deadline())?;
        let mut query_telemetry = None;
        let profile = Arc::clone(&prepared.profile);
        let started = self
            .run_sql_attempt(
                SqlAttemptInput {
                    context: &context,
                    request: &request,
                    deadline,
                    roster,
                    prepared,
                },
                &mut query_telemetry,
            )
            .await;
        if started.is_err() {
            profile.finish_unopened();
        }
        started
    }

    /// Derives one candidate's immutable Analytical identity from the attempt.
    ///
    /// Every field is already fixed by the time a candidate exists: the public
    /// identity is this request's own attempt id, and the two digests are the
    /// same aggregate snapshot and permission digests the read decision was
    /// audited under, so a graph registered later cannot describe a different
    /// query than the one that was authorized. The private graph identity is
    /// allocated separately on purpose — a leaked public identity into the
    /// distributed graph, or the reverse, is what the stage authority's
    /// identity isolation exists to refuse.
    ///
    /// Holding a candidate selects nothing. It is discarded unchanged by every
    /// pre-selection refusal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when a digest input is
    /// outside the bounded audit digest contract.
    fn candidate_attempt_context(
        attempt_id: QueryId,
        planned: &PlannedSqlCut,
    ) -> Result<analytical::AnalyticalAttemptContext, BifrostError> {
        Ok(analytical::AnalyticalAttemptContext {
            public_query_id: analytical::PublicQueryId::from_uuid(attempt_id.as_uuid()),
            datafusion_query_id: analytical::DataFusionQueryId::from_uuid(uuid::Uuid::now_v7()),
            snapshot_digest: aggregate_audit_digest(
                planned.cuts.iter().map(|cut| cut.snapshot_digest.as_str()),
            )?
            .as_str()
            .to_owned(),
            permission_digest: planned.permission_digest.as_str().to_owned(),
        })
    }

    /// Acquires every owner one built plan needs before it may execute.
    ///
    /// Admission, the retained physical projections, and the running-query
    /// registration are acquired together because a failure in any of them must
    /// release the ones already taken. The class is the root-derived one; no
    /// provisional class is ever admitted. The partitions are the ones the
    /// retained root was planned with, so the grant's sessions run its shape.
    ///
    /// # Errors
    ///
    /// Returns the stable admission, projection, or running-query conflict
    /// error, having already released any owner acquired earlier in the
    /// sequence.
    async fn admit_built_attempt(
        &self,
        context: &AuthorizedQueryContext,
        planned: &PlannedSqlCut,
        participant_cut: &OracleQueryAttemptCut,
        (query_class, target_partitions): (QueryClass, usize),
        deadline: Instant,
    ) -> Result<(AdmittedQueryGuard, RunningQueryTerminalOwner), BifrostError> {
        let admission = planned.profile.admission.timer();
        let mut admitted = self
            .admit_sql_query(
                context,
                query_class,
                target_partitions,
                deadline,
                participant_cut.attempt_id(),
            )
            .await?;
        admission.done();
        // Projected before any later transfer, never after: a selected
        // Analytical attempt moves this query's envelope out of the guard and
        // into the graph that owns it, and every physical projection is an
        // exact child split of that same envelope. Deriving them afterwards
        // would ask the guard for resources it no longer holds.
        if let Err(error) = admitted.retain_physical_projections(&planned.cuts) {
            return release_error(deadline, admitted, error, "projection rejection");
        }
        match self.register_running_query(context, query_class, &admitted, participant_cut) {
            Ok(running_query) => Ok((admitted, running_query)),
            Err(error) => release_error(deadline, admitted, error, "running-query rejection"),
        }
    }

    /// Pins one cut, builds one physical root, and derives this attempt's class.
    ///
    /// This is the whole pre-admission half of an attempt, kept together because
    /// no step between them may observe a class that does not yet exist: the
    /// cut is frozen class-neutral, the root is built on the minimum-grant
    /// planning shape, the class is derived from that exact root, and only then
    /// is the participant cut signed with it.
    ///
    /// # Errors
    ///
    /// Returns the stable catalog, planning, or roster error. Every one of them
    /// is terminal. A selection whose cut a captured Scribe proved stale is
    /// not an error: its captures are released, the cut is repinned from
    /// Postgres, and the root rebuilt under the same deadline, all before
    /// admission, so no row of a discarded selection is ever produced. Each
    /// retry is counted on the query's one profile as `selection_retries`.
    async fn classify_one_build(
        &self,
        input: ClassifyInput<'_>,
    ) -> Result<ClassifiedAttempt, BifrostError> {
        let ClassifyInput {
            context,
            request,
            deadline,
            mut roster,
            prepared: mut planned,
            query_telemetry,
        } = input;
        let retained = loop {
            if let Some(retained) = self
                .build_physical_root(context, request, &planned, &mut roster, deadline)
                .await?
            {
                break retained;
            }
            let tables = planned
                .cuts
                .iter()
                .map(|cut| cut.binding.table_ref.clone())
                .collect::<Vec<_>>();
            planned.profile.selection_retries.add(1);
            planned = self
                .planner
                .pin_cut(
                    context,
                    (planned.statement, &tables),
                    planned.access,
                    deadline,
                    &self.catalog,
                    Arc::clone(&planned.profile),
                )
                .await?;
        };
        let query_class = exec::query_class_for_root(retained.root.as_ref());
        planned.profile.classified(query_class);
        tracing::Span::current().record("query_class", query_class_label(query_class));
        let participant_cut = roster
            .finalize(query_class)
            .map_err(|_| BifrostError::OracleRoleUnavailable)?;
        // Started once across a possible stale retry.
        query_telemetry.get_or_insert_with(|| OracleTelemetry::start_query(query_class));
        let attempt = (query_class == QueryClass::Analytical)
            .then(|| {
                Self::candidate_attempt_context(participant_cut.attempt_id(), &planned)
            })
            .transpose()?;
        Ok(ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        })
    }

    /// Stages the read decision, then binds the pinned sources to the retained plan.
    ///
    /// No leaf can execute before its sources are bound, and none is bound
    /// before the decision that authorizes reading them is staged.
    ///
    /// # Errors
    ///
    /// Returns the stable audit or binding-validation error. Every one of them
    /// settles the sole attempt.
    fn audit_and_bind(
        &self,
        audit: CutAuditInput<'_>,
        retained: &RetainedPhysicalPlan,
        cut_deadline: DateTime<Utc>,
        profile: &profile::QueryProfile,
    ) -> Result<Arc<bindings::OracleExecutionBindings>, BifrostError> {
        let live = self.live_dispatch(
            audit.context,
            audit.query_class,
            audit.admitted,
            audit.permission_digest,
            audit.deadline,
        );
        audit_and_bind_with(
            self.audit.as_ref(),
            audit,
            retained,
            cut_deadline,
            live,
            profile,
        )
    }

    /// Runs one complete SQL attempt from one build to a settled query stream.
    ///
    /// The order here is the whole contract: the immutable cut is pinned or
    /// reused, one physical root is built through the pinned planner, the class
    /// is read from that root, the frozen roster is finalized and signed with
    /// it, the envelope is admitted, the cut is audited and its live tails
    /// drained, the bindings are published once, and the retained root is
    /// executed exactly once. This is the sole attempt the query is allowed:
    /// any failure it reaches is terminal, and every owner it took is released
    /// before return.
    ///
    /// # Errors
    ///
    /// Returns the stable planning, membership, admission, audit, visibility,
    /// timeout, or execution error that terminated the attempt.
    async fn run_sql_attempt(
        &self,
        input: SqlAttemptInput<'_>,
        query_telemetry: &mut Option<QueryTelemetryGuard>,
    ) -> Result<OracleQueryStream, BifrostError> {
        let SqlAttemptInput {
            context,
            request,
            deadline,
            roster,
            prepared,
        } = input;
        let ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        } = self
            .classify_one_build(ClassifyInput {
                context,
                request,
                deadline,
                roster,
                prepared,
                query_telemetry,
            })
            .await?;
        let (mut admitted, running_query) = self
            .admit_built_attempt(
                context,
                &planned,
                &participant_cut,
                (query_class, retained.config.target_partitions()),
                deadline,
            )
            .await?;
        if let Some(telemetry) = query_telemetry.as_mut() {
            telemetry.admitted();
        }
        let bound = match self.audit_and_bind(
            CutAuditInput {
                context,
                request,
                cuts: &planned.cuts,
                permission_digest: &planned.permission_digest,
                query_class,
                oracle_count: participant_cut.oracles().len(),
                deadline,
                admitted: &admitted,
            },
            &retained,
            participant_cut.deadline(),
            &planned.profile,
        ) {
            Ok(bound) => bound,
            Err(error) => return release_error(deadline, admitted, error, "source rejection"),
        };
        // Retained here only until execution: an Analytical query moves this
        // owner onto its graph, and what is left is what the stream still owes.
        let mut running_query = Some(running_query);
        let mut execution = match self
            .execute_retained_root(RetainedExecutionInput {
                retained,
                query_class,
                context,
                admitted: &mut admitted,
                participant_cut: &participant_cut,
                deadline,
                analytical: attempt.as_ref(),
                running_query: &mut running_query,
                profile: &planned.profile,
            })
            .await
        {
            Ok(execution) => execution,
            Err(error) => {
                return release_error(deadline, admitted, error, "execution rejection");
            }
        };
        // The terminal reads the one accumulator listing and live leaves record on.
        execution.degraded_sources = Arc::clone(bound.degraded());
        let settlement = AttemptSettlement::new(deadline, &participant_cut);
        let output = AttemptOutput::new(execution, admitted, running_query);
        let profile = planned
            .profile
            .is_enabled()
            .then(|| Arc::clone(&planned.profile));
        settle_attempt_output(output, settlement, query_telemetry, profile).await
    }

    /// Executes the one retained root, graphless or on the Analytical graph.
    ///
    /// An Interactive root runs on a session built from the admitted runtime and
    /// the retained planning config. An Analytical root transfers the admitted
    /// envelope once into the graph supervisor, publishes participants
    /// immediately before dispatch, and executes through the existing stage
    /// lifecycle. Neither path rebuilds the root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when process pressure keeps the
    /// query paused past its deadline,
    /// [`BifrostError::OracleRoleUnavailable`] when an Analytical root
    /// has no handle or attempt identity, and otherwise the stable admission,
    /// supervisor, reservation, runtime, or `DataFusion` execution error; every
    /// one of them is terminal.
    async fn execute_retained_root(
        &self,
        input: RetainedExecutionInput<'_>,
    ) -> Result<CutExecution, BifrostError> {
        execute_retained_root_with(
            &self.resources,
            self.analytical.as_deref(),
            &self.audit,
            input,
        )
        .await
    }

    /// Binds the admitted query's live Scribe dispatch capability.
    ///
    /// Every live fragment is signed with this one context: the admitted query
    /// identity, this leader's role fence, the tenant, the permission digest
    /// scoped to the pinned tables, and the admission-owned deadline and
    /// cancellation. Absent when this node composed no peer dispatcher, in
    /// which case discovery planned no live leaf either.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when the admitted query
    /// no longer holds its envelope, and [`BifrostError::QueryExecutionFailed`]
    /// when the permission digest cannot be derived.
    fn live_dispatch(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        admitted: &AdmittedQueryGuard,
        permission_digest: &QueryAuditDigest,
        deadline: Instant,
    ) -> Option<live::LiveDispatch> {
        let dispatcher = self.fragment_dispatcher.as_ref()?;
        Some(live::LiveDispatch::new(
            Arc::clone(dispatcher),
            dispatcher::DispatchContext {
                query_id: admitted.query_id,
                leader_node_id: admitted.leader.node_id,
                leader_fence: admitted.leader.fencing_token,
                tenant_id: context.data_tenant_id.as_uuid(),
                query_class,
                permission_digest: permission_digest.as_str().to_owned(),
                cancellation: admitted.cancellation.clone(),
                deadline: tokio::time::Instant::from_std(deadline),
            },
        ))
    }

    /// Inserts one admitted query against the ingress-captured membership cut.
    ///
    /// # Errors
    /// Returns a stable role or conflict error when the immutable cut cannot be retained,
    /// and [`BifrostError::QueryTimeout`] when the cut's deadline has already passed.
    fn register_running_query(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        admitted: &AdmittedQueryGuard,
        participant_cut: &OracleQueryAttemptCut,
    ) -> Result<RunningQueryTerminalOwner, BifrostError> {
        let now = Utc::now();
        if admitted.query_id != participant_cut.attempt_id()
            || admitted.leader.node_id != participant_cut.leader().node_id
            || admitted.leader.fencing_token != participant_cut.leader().fencing_token
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        if participant_cut.deadline() <= now {
            return Err(BifrostError::QueryTimeout);
        }
        let entry = RunningQueryEntry::with_cancellation(
            context.data_tenant_id,
            context.request_id.clone(),
            query_class,
            now,
            participant_cut.clone(),
            admitted.cancellation.clone(),
        );
        if !self.running_queries.insert(entry) {
            return Err(BifrostError::RunningQueryConflict);
        }
        Ok(RunningQueryTerminalOwner::new(
            Arc::clone(&self.running_queries),
            context.data_tenant_id,
            context.request_id.clone(),
        ))
    }

    /// Acquire the local admission owner for one SQL attempt.
    ///
    /// # Errors
    /// Returns the stable admission, timeout, cancellation, or SQL error from
    /// the retained Oracle admission owner.
    async fn admit_sql_query(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        target_partitions: usize,
        deadline: Instant,
        attempt_id: QueryId,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        let admitted = self
            .admission
            .admit_for_attempt(
                admission::PreparedAdmission {
                    tenant: context.data_tenant_id,
                    query_class,
                    target_partitions,
                    deadline,
                    cancellation: self.shutdown.child_token(),
                },
                attempt_id,
            )
            .await?;
        Ok(admitted)
    }

    /// Returns whether startup readiness completed and queries may enter admission.
    ///
    /// A composed Analytical half is a third input, not a parallel readiness
    /// state: a node retaining a graph it could not settle still holds that
    /// graph's supervisor guard, reservation residue, and charged envelope, so
    /// it must stop advertising itself even while startup is reconciled and
    /// admission has capacity. An Oracle composed without Analytical remains
    /// governed by the first two predicates alone.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.startup_reconciled()
            && self.admission.is_available()
            && self
                .analytical
                .as_ref()
                .is_none_or(|analytical| analytical.is_healthy())
    }

    /// Publishes a membership snapshot to future local admissions.
    pub fn refresh_membership(&self, snapshot: &ClusterSnapshot) {
        self.admission.refresh(snapshot);
    }

    /// Captures local admission and held peer grants without external IO.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn runtime_inspection(&self) -> OracleRuntimeInspection {
        OracleRuntimeInspection {
            held_grants: self.reservations.held_grants() as u64,
            ..self.admission.runtime_inspection()
        }
    }

    /// Captures every local readiness input without performing network or SQL IO.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn readiness_snapshot(&self) -> OracleReadinessSnapshot {
        OracleReadinessSnapshot {
            startup_reconciled: self.startup_reconciled(),
            live_oracles: self.cluster.snapshot().live_oracles().len(),
            total_slot_units: self.reservations.total_slot_units(),
        }
    }

    /// Reports whether local startup readiness completed before membership activation.
    ///
    /// Server boot uses this dependency-local phase to avoid waiting on
    /// [`Self::is_ready`], which intentionally also requires the later durable
    /// membership activation and immutable snapshot publication.
    #[must_use]
    pub fn startup_reconciled(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.shutdown.is_cancelled()
    }

    /// Awaits the exact startup result before role activation.
    ///
    /// # Errors
    /// Returns the startup task's own failure, a duplicate-wait invariant, or
    /// task loss. Every one of those leaves this Oracle unready.
    pub async fn await_startup(&self) -> Result<(), BifrostError> {
        let receiver = self
            .startup_result
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle startup result lock is poisoned".to_owned(),
            })?
            .take()
            .ok_or_else(|| BifrostError::Internal {
                detail: "Oracle startup result was already consumed".to_owned(),
            })?;
        receiver.await.map_err(|_| BifrostError::Internal {
            detail: "Oracle startup task ended without a result".to_owned(),
        })??;
        Ok(())
    }

    /// Borrows the tenant SQL root retained by the Oracle composition boundary.
    #[must_use]
    pub fn tenant_sql(&self) -> &ValaPostgres {
        &self.vala
    }

    /// Rejects new work, drains admission and lifecycle maintenance until
    /// `deadline`, releases this Oracle's caches, and reports what remains.
    ///
    /// [`Self::begin_shutdown`] synchronously rejects new work first. Admission
    /// and maintenance each wait at most until `deadline`; a maintenance task
    /// still running then is aborted, not completed, and queries still
    /// running keep their reservations. The planner's parse and plan caches
    /// are fenced and released first, then the catalog's snapshot and cut
    /// caches are retired, and the storage owner's caches are then fenced and
    /// released, so a scan still running cannot refill them; the
    /// region depot is retired, so a region returned later frees instead of
    /// parking; and footers released by those drops are swept, so only bytes
    /// a live borrower still holds remain. The report is sampled last: on
    /// timeout it carries the real residual queries and reservations rather
    /// than zero, and a nonzero retained settlement is logged with its
    /// pre-retirement sample and each footer still charged.
    /// Dropping this future can leave local cleanup to guard drop.
    ///
    /// # Panics
    ///
    /// Panics when the admission state lock is poisoned.
    pub async fn shutdown(&self, deadline: Instant) -> admission::OracleShutdownReport {
        self.begin_shutdown();
        self.shutdown_analytical_and_grants().await;
        self.admission.shutdown(deadline).await;
        self.await_maintenance_shutdown(deadline).await;
        let before = self.resources.settlement();
        self.planner.retire();
        self.catalog.retire_oracle_caches();
        self.resources.retire(self.catalog.objects().storage());
        self.resources.publish_settlement();
        let report = self.admission.shutdown_report();
        self.resources
            .warn_settlement_residual(&before, self.catalog.storage());
        if report.active_queries != 0 || report.queued_queries != 0 || report.peer_running != 0 {
            tracing::warn!(
                active_queries = report.active_queries,
                queued_queries = report.queued_queries,
                reserved_memory_bytes = report.reserved_memory_bytes,
                peer_running = report.peer_running,
                "Oracle shutdown reached deadline with residual local admission state"
            );
        }
        report
    }

    /// Releases analytical follower ownership and closes held peer grants
    /// before admission reports residual capacity.
    async fn shutdown_analytical_and_grants(&self) {
        // Before the capacity report, not after. A follower graph holds this
        // node's peer running permit through its lease, and a coordinator that
        // is itself shutting down will never send the message that would
        // release it — so a node that skipped this reports peer capacity still
        // charged for work that can no longer run.
        if let Some(analytical) = self.analytical.as_ref()
            && let Err(error) = analytical.worker().shutdown().await
        {
            tracing::warn!(
                %error,
                "Oracle analytical follower ownership did not release during shutdown"
            );
        }
        // Held grants keep capacity for leaders whose streams may still be
        // open, but no graph can run here any more, so they end now rather
        // than when each leader's stream happens to close.
        let closed = self.reservations.close_all();
        if closed != 0 {
            tracing::debug!(closed, "Oracle shutdown ended held peer grants");
        }
    }

    /// Waits for the background maintenance task to exit before `deadline`,
    /// aborting it if the deadline expires first.
    async fn await_maintenance_shutdown(&self, deadline: Instant) {
        let maintenance = self
            .maintenance
            .lock()
            .ok()
            .and_then(|mut handle| handle.take());
        if let Some(mut maintenance) = maintenance {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            if tokio::time::timeout(remaining, &mut maintenance)
                .await
                .is_err()
            {
                maintenance.abort();
            }
        }
    }

    /// Cancels Oracle lifecycle work without awaiting cleanup progress.
    ///
    /// This no-await operation is safe at an exhausted process deadline. It
    /// starts no external cleanup and leaves local guard cleanup authoritative.
    pub fn begin_shutdown(&self) {
        self.admission.close();
        self.shutdown.cancel();
    }

    /// Registers every pinned cut as a provider on one planning session.
    ///
    /// Every provider is planning-only: it captures the frozen source identity,
    /// schema, and tenant context, and nothing post-admission. The rows a Fused
    /// query returns arrive later through the execution bindings, so a provider
    /// built here is safe to plan against before the query is admitted.
    ///
    /// Providers start without live routes; the caller sets them once
    /// discovery has listed each table with the logical plan's scope, and
    /// before the physical plan reads them. Returns every registered provider
    /// for that purpose.
    ///
    /// With `access`, each execution table the statement reads is registered as
    /// a [`verification::PublishedProvider`] over the stored ones, and one it
    /// does not read is not registered at all.
    ///
    /// # Errors
    ///
    /// Returns a mapped `DataFusion` error when local hot sources cannot be
    /// resolved or a provider cannot be constructed, and the stable
    /// registration error when a binding cannot be installed.
    async fn build_cut_providers(
        &self,
        context: &AuthorizedQueryContext,
        (cuts, access): (&[PinnedSealedTable], Option<verification::ExecutionAccess>),
        default_catalog: &str,
        default_schema: &str,
    ) -> Result<(CutProviders, session::QueryCatalogList), BifrostError> {
        let mut providers = Vec::with_capacity(cuts.len());
        for cut in cuts {
            let hot_files = self.local_hot_sources(cut)?;
            tracing::debug!(
                target: "wyrd::oracle::planning",
                table = %cut.binding.table_ref.fqn(),
                iceberg_files = cut.iceberg_files.len(),
                hot_files = cut.hot_files.len(),
                "oracle cut provider registration"
            );
            let provider = OracleTableProvider::try_new(OracleTableInputs {
                table: cut.iceberg_table.clone(),
                cached_snapshot: Some(Arc::clone(&cut.cached_snapshot)),
                objects: Arc::clone(self.catalog.objects()),
                hot_files,
                context: context.clone(),
                table_name: cut.binding.table_ref.fqn(),
                live: None,
            })
            .await
            .map_err(|error| map_datafusion_error(&error))?;
            providers.push((cut, Arc::new(provider)));
        }
        let private = access.and_then(|access| {
            verification::PrivateTables::pinned(context.data_tenant_id, access, &providers)
        });
        let mut stored = Vec::with_capacity(cuts.len());
        let mut named = Vec::with_capacity(cuts.len());
        let mut entries = Vec::with_capacity(cuts.len());
        for (cut, provider) in providers {
            let table = &cut.binding.table_ref;
            stored.push(Arc::clone(&provider));
            let entry: Arc<dyn TableProvider> =
                if access.is_some() && verification::is_private(table) {
                    let Some(source) = private.as_ref().and_then(|tables| tables.publish(table))
                    else {
                        continue;
                    };
                    Arc::new(source)
                } else {
                    provider
                };
            named.push((table.fqn(), Arc::clone(&entry)));
            let schema_name = cut
                .binding
                .logical_namespace
                .strip_prefix("bifrost.")
                .filter(|name| !name.is_empty())
                .ok_or(BifrostError::QueryExecutionFailed)?;
            entries.push((
                schema_name.to_owned(),
                cut.binding.table_name.clone(),
                table.fqn(),
                entry,
            ));
        }
        let catalogs =
            session::QueryCatalogList::from_tables(default_catalog, default_schema, entries);
        Ok((CutProviders { stored, named }, catalogs))
    }

    /// Resolves leader-local hot file locations for one pinned cut.
    ///
    /// # Errors
    ///
    /// Returns metadata mismatch for process-size overflow or an invalid bound path.
    fn local_hot_sources(
        &self,
        cut: &PinnedSealedTable,
    ) -> Result<Vec<HotFileSource>, BifrostError> {
        cut.hot_files
            .iter()
            .map(|file| {
                let size_bytes = usize::try_from(file.file_size).map_err(|_| {
                    BifrostError::MetadataMismatch {
                        detail: "hot file size exceeds process bounds".to_owned(),
                    }
                })?;
                Ok(HotFileSource {
                    location: self
                        .catalog
                        .object_location(&cut.binding, &file.file_path)
                        .map_err(BifrostCatalogError::into_public)?,
                    size_bytes,
                    row_count: u64::try_from(file.row_count).ok(),
                    event_time:
                        crate::catalog::event_time::EventTimeStatistics::from_catalog_timestamps(
                            file.min_event_time,
                            file.max_event_time,
                        ),
                })
            })
            .collect()
    }

    /// Builds the one physical root this query will execute.
    ///
    /// Providers are registered on a planning-only session, the statement is
    /// lowered to its optimized logical plan, and only then are live Scribe
    /// streams listed, each with the scope (projected columns and filters)
    /// the plan reads from its table. The bytes the plan's scans read —
    /// published row groups its filters keep, hot files, and the listed live
    /// bytes — then narrow the pod's CPU- and locality-derived partitions
    /// (see [`crate::resources::partitioning::OraclePartitioning::scan_partitions`]), so a small scan
    /// runs as one stream and a large one keeps every core. The physical root
    /// is shaped once with that count, and the grant carries the same count,
    /// so a later grant sizes only its memory ceiling. When this node composed
    /// the Analytical owners the build runs through the pinned distributed
    /// planner, which is what lets the root come back as a `DistributedExec`;
    /// the class is then read from that root alone. That planner's settings are
    /// installed before the one logical optimizer pass, because they decide
    /// how subqueries are lowered for the physical build; its worker set is
    /// bound after live discovery, which may refreeze the roster.
    ///
    /// Nothing here admits, reserves, publishes, or reads a row. The planning
    /// session is dropped as soon as the root and its config are retained.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when this pod's CPU
    /// shape cannot be read, [`BifrostError::QueryTimeout`] when the deadline
    /// passes during planning, the stable listing errors of
    /// [`Self::discover_live_routes`], or the mapped planning failure, which
    /// is terminal for this query. `Ok(None)` reports a selection whose cut a
    /// captured Scribe proved stale by reporting a higher publication revision
    /// for its node: the stale cuts are evicted from the node's cut cache, the
    /// captures are released, and the caller repins from Postgres.
    /// Builds a `SessionConfig` for one query planning or cached restore with
    /// the one empty [`bifrost_execution::attempt::ExecutionAttemptLock`] and
    /// shared storage caches attached.
    fn build_session_config(&self, cap: usize) -> SessionConfig {
        let shape = crate::resources::OracleSessionShape::new(cap);
        // Installed empty before any planning happens. The lock owns no
        // runtime or memory; it is where every physical operator's attempt
        // cancellation, and a planned leaf's grant, live dispatch, and
        // degraded-source accounting, arrive once, after admission.
        let mut config = bindings::with_empty_attempt_lock(shape.session_config());
        if let Some(cache) = self.catalog.objects().storage().decoded_onpair_cache() {
            config = config.with_extension(Arc::clone(cache));
        }
        if let Some(cache) = self.catalog.objects().storage().immutable_file_cache() {
            config = config.with_extension(Arc::clone(cache));
        }
        config
    }

    /// Returns whether a query against `cuts` and `roster` is eligible for the
    /// persisted-only physical plan template cache.
    fn is_physical_template_eligible(
        &self,
        roster: &OracleQueryAttemptRoster,
        explanation: Option<Explanation>,
        cuts: &[PinnedSealedTable],
    ) -> bool {
        (self.analytical.is_none() || roster.oracles().len() <= 1)
            && explanation.is_none()
            && cuts.iter().all(|cut| cut.hot_files.is_empty())
    }

    /// Evicts every stale table cut reported by live discovery and logs the
    /// discard.
    fn evict_stale_cuts(&self, tenant_id: DataTenantId, stale: &[TableRef]) {
        for table in stale {
            self.catalog.evict_cut(tenant_id, table);
        }
        tracing::debug!(
            tables = stale.len(),
            "Oracle discards a selection whose cut predates a Scribe's publication"
        );
    }

    /// Attempts to satisfy `request` from the snapshot-pinned physical plan
    /// template cache after verifying live-tail emptiness and payload-read
    /// authorization.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when a cached template touches
    /// gateway payload columns without permission, or any live-discovery error.
    async fn try_restore_cached_physical_root(
        &self,
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
        roster: &mut OracleQueryAttemptRoster,
        (key_parts, cap, explanation, deadline): (
            &PhysicalPlanKeyParts,
            usize,
            Option<Explanation>,
            Instant,
        ),
    ) -> Result<PhysicalTemplateProbe, BifrostError> {
        let cuts = planned.cuts.as_slice();
        let key_ref = planner::PhysicalPlanCacheKeyRef {
            tenant_id: context.data_tenant_id,
            sql: &request.sql,
            params: &key_parts.params,
            snapshots: &key_parts.snapshots,
            verification_scope: &key_parts.verification_scope,
            service_population: &key_parts.service_population,
            row_limit: request.row_limit,
            partition_cap: cap,
        };
        let Some(cached) = self.planner.get_physical_plan_ref(&key_ref) else {
            return Ok(PhysicalTemplateProbe::Miss(None));
        };
        // Every statement selects its own sources: a template hit still
        // captures each frozen Scribe, so rows acknowledged since the
        // template was built are never skipped.
        let live = if self.tail_discovery.is_none() {
            LiveDiscovery::default()
        } else {
            let listing = planned.profile.scribe_listing.timer();
            let live = self
                .discover_live_routes(
                    roster,
                    cuts,
                    LiveListingScopes::Cached(&cached.template.listing_scopes),
                    &planned.authorization,
                    deadline,
                )
                .await?;
            listing.done();
            live
        };
        if !live.stale.is_empty() {
            self.evict_stale_cuts(context.data_tenant_id, &live.stale);
            return Ok(PhysicalTemplateProbe::StaleCut);
        }
        // Re-evaluate template eligibility against the final frozen roster:
        // live discovery may have refrozen membership and introduced new
        // Oracle workers, which must take the cold Analytical path rather
        // than restoring an old single-Oracle local template.
        let still_eligible = self.is_physical_template_eligible(roster, explanation, cuts);
        let no_live_routes = live.tables.values().all(|routes| routes.routes.is_empty());
        if still_eligible
            && no_live_routes
            && let Some(restored) = self.restore_cached_template_for_context(
                context,
                &cached.template,
                roster,
                cap,
                live.listing_lost,
            )?
        {
            return Ok(PhysicalTemplateProbe::Restored(restored));
        }
        // Live routes appeared or restore failed: evict the persisted-only
        // entry so subsequent queries during active ingest do not repeat
        // this probe; carry the discovery and deadline into fresh planning.
        if still_eligible || !no_live_routes {
            self.planner.invalidate_physical_plan_ref(&key_ref);
        }
        Ok(PhysicalTemplateProbe::Miss(Some((
            cached.template.listing_scopes.clone(),
            live,
        ))))
    }

    /// Authorizes gateway payload access and restores a fresh physical plan
    /// from `template` when restoration succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when `template` touches gateway
    /// payload columns without the required permission.
    fn restore_cached_template_for_context(
        &self,
        context: &AuthorizedQueryContext,
        template: &planner::PhysicalPlanTemplate,
        roster: &OracleQueryAttemptRoster,
        cap: usize,
        live_listing_lost: bool,
    ) -> Result<Option<RetainedPhysicalPlan>, BifrostError> {
        if template.touches_gateway_payload
            && !context
                .principal
                .effective_permissions
                .contains(&Permission::gateway_payload_read())
        {
            tracing::warn!(
                request_id = %context.request_id,
                "Oracle refused a cached query reaching gateway payload columns without payload-read authority"
            );
            return Err(BifrostError::QueryForbidden);
        }
        let Ok(root) =
            restore_cached_physical_plan(template, self.catalog.objects(), context.data_tenant_id)
        else {
            return Ok(None);
        };
        metrics::counter!("oracle_query_row_groups_sized_total")
            .increment(template.sized_row_groups);
        #[cfg(feature = "test-support")]
        record_physical_build(&roster.fingerprint());
        #[cfg(feature = "test-support")]
        PHYSICAL_TEMPLATE_RESTORES.fetch_add(1, Ordering::SeqCst);
        let _ = roster;
        let mut config = self.build_session_config(cap);
        config.options_mut().execution.target_partitions = template.target_partitions;
        Ok(Some(RetainedPhysicalPlan {
            config,
            root,
            answer: RootAnswer::Rows,
            live_listing_lost,
        }))
    }

    /// Resolves live routes for `scans` (reusing `probed_live` when scopes
    /// match), evicting stale cuts and attaching surviving routes to
    /// `registered` providers.
    ///
    /// # Errors
    ///
    /// Propagates live-route discovery errors.
    async fn resolve_and_attach_live_routes(
        &self,
        context: &AuthorizedQueryContext,
        planned: &PlannedSqlCut,
        roster: &mut OracleQueryAttemptRoster,
        scans: &sizing::OracleScans,
        registered: &[Arc<OracleTableProvider>],
        (probed_live, deadline): (Option<ProbedLiveDiscovery>, Instant),
    ) -> Result<Option<LiveDiscovery>, BifrostError> {
        let cuts = planned.cuts.as_slice();
        let live = if let Some((probed_scopes, live)) = probed_live
            && scans.snapshot_listing_scopes(cuts) == probed_scopes
        {
            live
        } else {
            let listing = planned.profile.scribe_listing.timer();
            let live = self
                .discover_live_routes(
                    roster,
                    cuts,
                    LiveListingScopes::Planned(scans),
                    &planned.authorization,
                    deadline,
                )
                .await?;
            listing.done();
            live
        };
        if !live.stale.is_empty() {
            self.evict_stale_cuts(context.data_tenant_id, &live.stale);
            return Ok(None);
        }
        for provider in registered {
            if let Some(routes) = live.tables.get(provider.table()) {
                provider.set_live(routes.clone());
            }
        }
        Ok(Some(live))
    }

    /// Sizes `scans` under `deadline`, updates `planning`'s target partitions,
    /// and returns `(target_partitions, sized_row_groups)`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] on deadline expiry or the mapped
    /// `DataFusion` sizing error.
    async fn size_and_configure_partitions(
        &self,
        planning: &SessionContext,
        scans: &sizing::OracleScans,
        cap: usize,
        deadline: Instant,
        profile: &profile::QueryProfile,
    ) -> Result<(usize, u64), BifrostError> {
        let sizing = profile.scan_sizing.timer();
        let scanned = Self::before_deadline(deadline, scans.scan_size(&planning.state()))
            .await?
            .map_err(|error| map_datafusion_error(&error))?;
        // Read beside `oracle_query_row_groups_scanned_total`: sizing that
        // keeps far more row groups than the scan reads has lost its pruning.
        metrics::counter!("oracle_query_row_groups_sized_total").increment(scanned.row_groups);
        let target_partitions = self
            .admission
            .partitioning()
            .scan_partitions(scanned.bytes, cap);
        planning
            .state_ref()
            .write()
            .config_mut()
            .options_mut()
            .execution
            .target_partitions = target_partitions;
        sizing.done();
        tracing::debug!(
            target: "wyrd::oracle::planning",
            scanned_bytes = scanned.bytes,
            sized_row_groups = scanned.row_groups,
            target_partitions,
            cap,
            "Oracle sized the query's partitions from its scanned bytes"
        );
        Ok((target_partitions, scanned.row_groups))
    }

    /// Caches `root` as a persisted-only physical plan template when eligible,
    /// returning a freshly restored execution instance so cached templates
    /// never retain mutable operator state.
    fn maybe_cache_physical_plan(
        &self,
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
        logical: &datafusion::logical_expr::LogicalPlan,
        scans: &sizing::OracleScans,
        (root, physical_key_parts, cap, target_partitions, sized_row_groups): (
            Arc<dyn ExecutionPlan>,
            Option<PhysicalPlanKeyParts>,
            usize,
            usize,
            u64,
        ),
    ) -> Arc<dyn ExecutionPlan> {
        if let Some(template) = prepare_cached_physical_plan(
            &root,
            scans.snapshot_listing_scopes(&planned.cuts),
            target_partitions,
            sized_row_groups,
            plan_reaches_gateway_payload(logical),
        ) && let Ok(restored) =
            restore_cached_physical_plan(&template, self.catalog.objects(), context.data_tenant_id)
        {
            // Never execute `template.plan`: run the freshly restored instance
            // so cached templates never retain mutable operator state or
            // per-query memory reservations.
            let key_parts = physical_key_parts
                .unwrap_or_else(|| PhysicalPlanKeyParts::build(context, request, planned));
            let phys_key = planner::PhysicalPlanCacheKey {
                tenant_id: context.data_tenant_id,
                sql: request.sql.clone(),
                params: key_parts.params,
                snapshots: key_parts.snapshots,
                verification_scope: key_parts.verification_scope,
                service_population: key_parts.service_population,
                row_limit: request.row_limit,
                partition_cap: cap,
            };
            self.planner.put_physical_plan(phys_key, template);
            return restored;
        }
        root
    }

    /// Builds the per-query planning [`SessionContext`] with cut providers
    /// registered and optional Analytical planning hooks attached.
    ///
    /// # Errors
    ///
    /// Returns any provider registration or analytical planning setup error.
    async fn prepare_planning_session(
        &self,
        context: &AuthorizedQueryContext,
        planned: &PlannedSqlCut,
        cap: usize,
    ) -> Result<(SessionContext, CutProviders), BifrostError> {
        let config = self.build_session_config(cap);
        let default_catalog = config.options().catalog.default_catalog.clone();
        let default_schema = config.options().catalog.default_schema.clone();
        let providers = planned.profile.provider_setup.timer();
        let (cut_providers, catalogs) = self
            .build_cut_providers(
                context,
                (planned.cuts.as_slice(), planned.access),
                &default_catalog,
                &default_schema,
            )
            .await?;
        let state = session::OracleSessionTemplate::shared()
            .session_with_catalog(config, Arc::new(catalogs));
        // One session plans the query from its logical plan to its physical
        // root, so the logical optimizer runs once, under the settings of the
        // planner that builds the root.
        let planning = SessionContext::new_with_state(match self.analytical.as_ref() {
            Some(handle) => handle.planning_state(state)?,
            None => state,
        });
        providers.done();
        Ok((planning, cut_providers))
    }

    /// Runs logical planning under the query deadline, returning the logical
    /// plan and whether it is cacheable for template storage.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] or the mapped logical planning
    /// error.
    async fn plan_logical_under_deadline(
        &self,
        planning: &SessionContext,
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
        named: &[(String, Arc<dyn TableProvider>)],
        deadline: Instant,
    ) -> Result<(datafusion::logical_expr::LogicalPlan, bool), BifrostError> {
        let logical_planning = planned.profile.physical_planning.timer();
        let (logical, cacheable) = Self::before_deadline(
            deadline,
            Self::plan_logical_cached(
                planning,
                context,
                &planned.statement,
                &request.params,
                request.row_limit,
                Some(LogicalPlanCacheContext {
                    planner: &self.planner,
                    sql: &request.sql,
                    cuts: planned.cuts.as_slice(),
                    access: planned.access,
                    named,
                    is_distributed: self.analytical.is_some(),
                }),
            ),
        )
        .await?
        .map_err(|OracleExecutionError::Public(error)| error)?;
        logical_planning.done();
        if reaches_payload_columns(&logical)? {
            planned.profile.record_payload_read();
        }
        Ok((logical, cacheable))
    }

    /// Runs physical planning and Vortex plan fusion under `deadline`, binding
    /// analytical planning workers beforehand when distributed execution is
    /// configured.
    ///
    /// # Errors
    ///
    /// Returns worker-binding, timeout, or mapped physical planning errors.
    async fn plan_fused_physical_under_deadline(
        &self,
        planning: &SessionContext,
        logical: &datafusion::logical_expr::LogicalPlan,
        roster: &OracleQueryAttemptRoster,
        deadline: Instant,
        profile: &profile::QueryProfile,
    ) -> Result<Arc<dyn ExecutionPlan>, BifrostError> {
        #[cfg(feature = "test-support")]
        record_physical_build(&roster.fingerprint());
        if let Some(handle) = self.analytical.as_ref() {
            handle.bind_planning_workers(planning, roster.oracles())?;
        }
        #[cfg(feature = "test-support")]
        if self.take_analytical_plan_failure() {
            return Err(BifrostError::QueryExecutionFailed);
        }
        let physical_planning = profile.physical_planning.timer();
        // Planning reads manifests and Parquet footers, so it runs under the
        // query deadline like every other read.
        let root = Self::before_deadline(deadline, Self::plan_physical(planning, logical))
            .await?
            .map_err(|error| map_query_planning_error(&error))?;
        physical_planning.done();
        Ok(fused::fuse_vortex_plans(root))
    }

    /// Builds the one physical root the pinned attempt executes, from a cached
    /// template when one serves it, else by planning the statement.
    ///
    /// Returns `None` when a captured Scribe proved a pinned cut stale, so the
    /// caller pins again. A root answers with what the request may be shown:
    /// its rows, its operators, or for a restricted reader its row count.
    ///
    /// # Errors
    ///
    /// Returns the stable planning, authorization, live-discovery or
    /// [`BifrostError::QueryTimeout`] error.
    async fn build_physical_root(
        &self,
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
        roster: &mut OracleQueryAttemptRoster,
        deadline: Instant,
    ) -> Result<Option<RetainedPhysicalPlan>, BifrostError> {
        let cuts = planned.cuts.as_slice();
        let cap = self.admission.session_partitions(planned.local_ratio)?;
        let explanation = Explanation::of(&planned.statement);
        let physical_key_parts = self
            .is_physical_template_eligible(roster, explanation, cuts)
            .then(|| PhysicalPlanKeyParts::build(context, request, planned));
        let probed_live = if let Some(ref key_parts) = physical_key_parts {
            match self
                .try_restore_cached_physical_root(
                    context,
                    request,
                    planned,
                    roster,
                    (key_parts, cap, explanation, deadline),
                )
                .await?
            {
                PhysicalTemplateProbe::Restored(plan) => return Ok(Some(plan)),
                PhysicalTemplateProbe::StaleCut => return Ok(None),
                PhysicalTemplateProbe::Miss(probed) => probed,
            }
        } else {
            None
        };
        let (planning, providers) = self.prepare_planning_session(context, planned, cap).await?;
        let (logical, logical_cacheable) = self
            .plan_logical_under_deadline(
                &planning,
                context,
                request,
                planned,
                &providers.named,
                deadline,
            )
            .await?;
        let scans = sizing::OracleScans::collect(&logical);
        let Some(live) = self
            .resolve_and_attach_live_routes(
                context,
                planned,
                roster,
                &scans,
                &providers.stored,
                (probed_live, deadline),
            )
            .await?
        else {
            return Ok(None);
        };
        let (target_partitions, sized_row_groups) = self
            .size_and_configure_partitions(&planning, &scans, cap, deadline, &planned.profile)
            .await?;
        let mut root = self
            .plan_fused_physical_under_deadline(
                &planning,
                &logical,
                roster,
                deadline,
                &planned.profile,
            )
            .await?;
        if self.is_physical_template_eligible(roster, explanation, cuts)
            && logical_cacheable
            && !scans.had_cold_sizing()
            && live.tables.values().all(|routes| routes.routes.is_empty())
        {
            root = self.maybe_cache_physical_plan(
                context,
                request,
                planned,
                &logical,
                &scans,
                (
                    root,
                    physical_key_parts,
                    cap,
                    target_partitions,
                    sized_row_groups,
                ),
            );
        }
        Ok(Some(RetainedPhysicalPlan {
            config: planning.copied_config(),
            root: match explanation {
                Some(Explanation::Plan) => Explanation::plan_root(
                    &logical,
                    (!planned.restricted).then_some(root.as_ref()),
                ),
                _ => root,
            },
            answer: RootAnswer::to(explanation, planned.restricted),
            live_listing_lost: live.listing_lost,
        }))
    }

    /// Runs one planning step under the query deadline.
    ///
    /// A plain `fn` rather than an `async fn`: an `async fn` would hold `step`
    /// as an argument and again inside the `Timeout` it is moved into, so the
    /// caller's future would store the step twice.
    ///
    /// # Errors
    ///
    /// The returned future yields [`BifrostError::QueryTimeout`] when the
    /// deadline passes first.
    fn before_deadline<T>(
        deadline: Instant,
        step: impl std::future::Future<Output = T>,
    ) -> impl std::future::Future<Output = Result<T, BifrostError>> {
        futures_util::FutureExt::map(
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), step),
            |outcome| outcome.map_err(|_| BifrostError::QueryTimeout),
        )
    }

    /// Lists every pinned table's reported Scribe streams before physical
    /// planning, each table under the scope `scans` reads from it, so every
    /// route carries the live bytes the query will scan.
    ///
    /// Discovery lists exactly the attempt's frozen Scribe roster; its routes
    /// name exact Scribe incarnations and writer epochs and retain no rows.
    /// Every listing carries `authorization`, the boundary this attempt was
    /// planned under, which each Scribe validates before it captures. A
    /// stale-epoch answer means the roster itself is stale, so the attempt
    /// restarts once before any row: the roster is refrozen from a refreshed
    /// membership snapshot and every table is listed again against it, never
    /// mixing nodes from two cuts. A Scribe that is unavailable, or still stale
    /// on the refrozen roster, is known live-source loss: that table's live
    /// sources are omitted and the query is `Degraded`. Every other listing
    /// failure reveals a credential, tenant, binding, or state fault and fails
    /// the query. A node without discovery or a peer dispatcher plans no live
    /// source at all.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when the deadline has elapsed,
    /// [`BifrostError::QueryVisibilityUnavailable`] when a pinned table has no
    /// wire binding, [`BifrostError::OracleRoleUnavailable`] when the roster
    /// cannot be refrozen, [`BifrostError::QueryPeerSecurity`] when listing is
    /// refused for credential, tenant, or binding reasons, and
    /// [`BifrostError::QueryExecutionFailed`] for any other listing fault.
    async fn discover_live_routes(
        &self,
        roster: &mut OracleQueryAttemptRoster,
        cuts: &[PinnedSealedTable],
        scopes: LiveListingScopes<'_>,
        authorization: &boundary::AuthorizationBoundary,
        deadline: Instant,
    ) -> Result<LiveDiscovery, BifrostError> {
        let (Some(discovery), Some(_)) = (
            self.tail_discovery.as_ref(),
            self.fragment_dispatcher.as_ref(),
        ) else {
            return Ok(LiveDiscovery::default());
        };
        if let Some(discovered) = self
            .list_live_routes(discovery, roster, (cuts, scopes, authorization), deadline, false)
            .await?
        {
            return Ok(discovered);
        }
        tracing::info!("Oracle restarts live discovery once on a refrozen Scribe roster");
        *roster = self.refreeze_roster(roster).await?;
        self.list_live_routes(discovery, roster, (cuts, scopes, authorization), deadline, true)
            .await?
            .ok_or(BifrostError::QueryExecutionFailed)
    }

    /// Lists every pinned table once against one frozen roster, each under
    /// its scope in `scopes`.
    ///
    /// Returns `Ok(None)` when a Scribe answered with a stale identity and
    /// `stale_is_loss` is false, which asks the caller to refreeze and restart;
    /// with `stale_is_loss` a stale answer is recorded as listing loss instead.
    ///
    /// # Errors
    ///
    /// Returns the same stable errors as [`Self::discover_live_routes`], except
    /// roster refreeze failure.
    async fn list_live_routes(
        &self,
        discovery: &Arc<dyn TailStreamDiscovery>,
        roster: &OracleQueryAttemptRoster,
        (cuts, scopes, authorization): (
            &[PinnedSealedTable],
            LiveListingScopes<'_>,
            &boundary::AuthorizationBoundary,
        ),
        deadline: Instant,
        stale_is_loss: bool,
    ) -> Result<Option<LiveDiscovery>, BifrostError> {
        let mut discovered = LiveDiscovery::default();
        for cut in cuts {
            let binding = tail_discovery::wire_binding(cut)?;
            let default_scope;
            let owned_scope;
            let scope: &crate::scan_sizing::ScanScope = match scopes {
                LiveListingScopes::Planned(scans) => {
                    owned_scope = scans.listing_scope(&cut.binding.table_ref.fqn());
                    &owned_scope
                }
                LiveListingScopes::Cached(cached_scopes) => {
                    let table_fqn = cut.binding.table_ref.fqn();
                    if let Some((_, scope)) =
                        cached_scopes.iter().find(|(fqn, _)| fqn == &table_fqn)
                    {
                        scope
                    } else {
                        default_scope = crate::scan_sizing::ScanScope::default();
                        &default_scope
                    }
                }
            };
            let discovered_tail = match discovery
                .discover(
                    &binding,
                    scope,
                    roster.scribes(),
                    roster.attempt_id().as_uuid(),
                    authorization,
                    deadline,
                )
                .await
            {
                Ok(discovered_tail) => discovered_tail,
                Err(_) if Instant::now() >= deadline => {
                    return Err(BifrostError::QueryTimeout);
                }
                Err(TailReadError::StaleIdentity) if !stale_is_loss => return Ok(None),
                Err(error @ (TailReadError::Unavailable { .. } | TailReadError::StaleIdentity)) => {
                    tracing::warn!(
                        table = %binding.table,
                        ?error,
                        "Oracle omits live sources for a table whose streams could not be listed"
                    );
                    discovered.listing_lost = true;
                    continue;
                }
                Err(error) => return Err(map_tail_listing_refusal(&binding.table, error)),
            };
            if discovered_tail.revisions.iter().any(|(node_id, revision)| {
                *revision > cut.publication_revisions.get(node_id).copied().unwrap_or(0)
            }) {
                discovered.stale.push(cut.binding.table_ref.clone());
            }
            if discovered_tail.routes.is_empty() {
                continue;
            }
            let table_routes = build_live_table_routes(
                discovery,
                roster,
                binding,
                discovered_tail.routes,
                deadline,
            )?;
            discovered
                .tables
                .insert(cut.binding.table_ref.fqn(), table_routes);
        }
        Ok(Some(discovered))
    }

    /// Freezes a replacement roster for the same attempt from fresh membership.
    ///
    /// The attempt identity, leader, and deadline are kept; only membership is
    /// reread, so the replacement names the Scribe incarnations serving now.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] when membership cannot be
    /// refreshed or the refreshed snapshot cannot freeze a roster for this
    /// leader before the deadline.
    async fn refreeze_roster(
        &self,
        roster: &OracleQueryAttemptRoster,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        self.cluster
            .refresh_snapshot()
            .await
            .map_err(|_| BifrostError::OracleRoleUnavailable)?;
        self.freeze_roster(
            &self.cluster.snapshot(),
            roster.attempt_id(),
            roster.deadline(),
        )
    }

    /// Lowers one validated statement to its authorized, optimized logical plan.
    ///
    /// The statement is cloned, never consumed, so a stale-selection rebuild
    /// lowers the same unbound statement against its fresh providers and
    /// parameter bindings.
    ///
    /// `params[i]` replaces placeholder `$(i + 1)` as a literal in the logical
    /// plan before optimization, so a bound value is data and never SQL text,
    /// and the optimizer's type coercion widens it to the compared column.
    /// A placeholder without a value is a planning refusal.
    ///
    /// # Errors
    ///
    /// Returns a repairable invalid-query refusal carrying the planner's
    /// message for typed SQL, schema, or unsupported-feature errors, however
    /// `DataFusion` wraps or collects them. Other planning failures retain
    /// their stable public mapping without exposing dependency diagnostics.
    ///
    /// The optimized plan passes the payload-column gate before it is
    /// returned, so a projection or filter reaching `bifrost.gateway.calls`
    /// payload content without payload-read authority never becomes
    /// executable. Before optimization, [`restrict_verification_rows`]
    /// limits every managed verification scan to the reader's visible rows.
    #[cfg(test)]
    async fn plan_logical(
        session: &SessionContext,
        context: &AuthorizedQueryContext,
        statement: &DfStatement,
        params: &[QueryParam],
        row_limit: Option<u32>,
    ) -> Result<datafusion::logical_expr::LogicalPlan, OracleExecutionError> {
        Self::plan_logical_cached(session, context, statement, params, row_limit, None)
            .await
            .map(|(plan, _)| plan)
    }

    /// Lowers `statement` to an optimized, authorized `LogicalPlan`, reusing a
    /// cached post-optimization or pre-bind template from `OraclePlanner` when
    /// `cache_ctx` is provided and rebinding every `TableScan::source` to the
    /// current cut's providers.
    ///
    /// Returns `(plan, cacheable)`, where `cacheable` is `true` only when the
    /// pre-optimization plan contained no volatile or stable scalar functions
    /// (such as `now()` or `random()`) whose results depend on execution time
    /// or call site.
    ///
    /// # Errors
    ///
    /// Returns [`OracleExecutionError`] when SQL lowering, parameter binding,
    /// or logical optimization fails (mapped via `map_sql_planning_error`),
    /// when managed-table row restrictions cannot be applied, or when
    /// `authorize_payload_columns` rejects an unauthorized payload column.
    async fn plan_logical_cached(
        session: &SessionContext,
        context: &AuthorizedQueryContext,
        statement: &DfStatement,
        params: &[QueryParam],
        row_limit: Option<u32>,
        cache_ctx: Option<LogicalPlanCacheContext<'_>>,
    ) -> Result<(datafusion::logical_expr::LogicalPlan, bool), OracleExecutionError> {
        let opt_key = cache_ctx
            .as_ref()
            .map(|ctx| planner::OptimizedLogicalPlanCacheKey {
                tenant_id: context.data_tenant_id,
                sql: ctx.sql.to_owned(),
                params: planner::CacheableQueryParam::from_slice(params),
                tables: ctx.tables(),
                verification_scope: planner::VerificationRowScope::for_query(
                    context, ctx.cuts, ctx.access,
                ),
                service_population: planner::ServicePopulationScope::for_context(context),
                row_limit,
                is_distributed: ctx.is_distributed,
            });
        if let (Some(ctx), Some(key)) = (&cache_ctx, &opt_key)
            && let Some(template) = ctx.planner.get_optimized_logical_plan(key)
            && let Some(rebound) =
                rebind_logical_plan_sources(template.plan.clone(), ctx.named)
        {
            authorize_payload_columns(context, &rebound)?;
            return Ok((rebound, true));
        }

        let plan = if let Some(ctx) = &cache_ctx {
            let key: planner::LogicalPlanCacheKey =
                (ctx.sql.to_owned(), ctx.tables(), ctx.access);
            if let Some(template) = ctx.planner.get_logical_plan(&key)
                && let Some(rebound) =
                    rebind_logical_plan_sources(template.plan.clone(), ctx.named)
            {
                rebound
            } else {
                let built = session
                    .state()
                    .statement_to_plan(explained_select(statement).clone())
                    .await
                    .map_err(|error| map_sql_planning_error(&error))?;
                if let Some(template) = strip_logical_plan_sources(built.clone()) {
                    ctx.planner.put_logical_plan(key, template);
                }
                built
            }
        } else {
            session
                .state()
                .statement_to_plan(explained_select(statement).clone())
                .await
                .map_err(|error| map_sql_planning_error(&error))?
        };
        // Check volatility before logical optimization folds `now()` /
        // `current_timestamp()` into timestamp literals.
        let cacheable = logical_plan_is_cacheable(&plan);
        let plan = restrict_verification_rows(context, plan)?;
        let plan = restrict_service_population(context, plan)?;
        let plan = match row_limit {
            Some(limit) => datafusion::logical_expr::LogicalPlanBuilder::from(plan)
                .limit(0, Some(usize::try_from(limit).unwrap_or(usize::MAX)))
                .and_then(datafusion::logical_expr::LogicalPlanBuilder::build)
                .map_err(|error| map_sql_planning_error(&error))?,
            None => plan,
        };
        let frame = session
            .execute_logical_plan(plan)
            .await
            .and_then(|frame| frame.with_param_values(bind_values(params)))
            .map_err(|error| map_sql_planning_error(&error))?;
        let plan = frame
            .into_optimized_plan()
            .map_err(|error| map_sql_planning_error(&error))?;
        authorize_payload_columns(context, &plan)?;
        if cacheable
            && let (Some(ctx), Some(key)) = (&cache_ctx, opt_key)
            && let Some(stripped) = strip_logical_plan_sources(plan.clone())
        {
            ctx.planner.put_optimized_logical_plan(key, stripped);
        }
        Ok((plan, cacheable))
    }

    /// Builds the physical root of `logical`, a plan [`Self::plan_logical_cached`]
    /// already optimized and authorized, through `session`'s registered
    /// query planner.
    ///
    /// `SessionState::create_physical_plan` would optimize the plan again; the
    /// planner is called directly so the logical optimizer runs once per query
    /// and the plan the payload gate inspected is the plan that executes. The
    /// physical optimizer still runs inside the planner.
    ///
    /// # Errors
    ///
    /// Returns the planner's `DataFusion` error unchanged.
    async fn plan_physical(
        session: &SessionContext,
        logical: &datafusion::logical_expr::LogicalPlan,
    ) -> datafusion::error::Result<Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
        let state = session.state();
        state
            .query_planner()
            .create_physical_plan(logical, &state)
            .await
    }
}

/// Borrowed inputs for looking up and rebinding a cached pre-bind or
/// post-optimization `LogicalPlan` template.
struct LogicalPlanCacheContext<'a> {
    /// Planner owning the bounded logical-plan template caches.
    planner: &'a OraclePlanner,
    /// Validated SQL text used as part of the cache key.
    sql: &'a str,
    /// Pinned table cuts supplying `(TableUid, current_schema_id)` keys.
    cuts: &'a [PinnedSealedTable],
    /// What the statement may read of the published executions.
    access: Option<verification::ExecutionAccess>,
    /// The current cut's providers by table name, to rebind into
    /// `TableScan::source`.
    named: &'a [(String, Arc<dyn TableProvider>)],
    /// Whether distributed planner settings were active for this session.
    is_distributed: bool,
}

impl LogicalPlanCacheContext<'_> {
    /// Each pinned table and the schema it is cut at, as the cache keys hold
    /// them.
    fn tables(&self) -> Vec<(TableUid, i32)> {
        let schema = |cut: &PinnedSealedTable| cut.iceberg_table.metadata().current_schema_id();
        let cuts = self.cuts.iter();
        cuts.map(|cut| (cut.table_uid, schema(cut))).collect()
    }
}

/// Returns whether `plan` (including subqueries) contains only immutable
/// scalar functions, making its post-optimization form safe to cache across
/// executions.
///
/// `Stable` functions such as `now()` / `current_timestamp()` and `Volatile`
/// functions such as `random()` / `uuid()` depend on the execution timestamp
/// or call site and must never be frozen into a cached plan.
fn logical_plan_is_cacheable(plan: &datafusion::logical_expr::LogicalPlan) -> bool {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::logical_expr::{Expr, Volatility};

    let mut cacheable = true;
    let _ = plan.apply_with_subqueries(|node| {
        let _ = node.apply_expressions(|expr| {
            let _ = expr.apply(|sub| {
                if let Expr::ScalarFunction(func) = sub
                    && func.func.signature().volatility != Volatility::Immutable
                {
                    cacheable = false;
                    return Ok(TreeNodeRecursion::Stop);
                }
                Ok(TreeNodeRecursion::Continue)
            });
            Ok(if cacheable {
                TreeNodeRecursion::Continue
            } else {
                TreeNodeRecursion::Stop
            })
        });
        Ok(if cacheable {
            TreeNodeRecursion::Continue
        } else {
            TreeNodeRecursion::Stop
        })
    });
    cacheable
}

/// Returns whether any `TableScan` in `plan` (including subqueries) reads or
/// filters a sensitive `bifrost.gateway.calls` payload column.
fn plan_reaches_gateway_payload(plan: &datafusion::logical_expr::LogicalPlan) -> bool {
    use crate::tables::{CallsTable, DomainTable};
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::logical_expr::LogicalPlan;

    let calls = format!("bifrost.{}.{}", CallsTable::NAMESPACE, CallsTable::NAME);
    let payload = CallsTable::SENSITIVE_PAYLOAD_COLUMNS;
    let mut reached = false;
    let _ = plan.apply_with_subqueries(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && scan.table_name.to_string() == calls
        {
            reached = scan
                .projected_schema
                .fields()
                .iter()
                .any(|field| payload.contains(&field.name().as_str()))
                || scan.filters.iter().any(|filter| {
                    filter
                        .column_refs()
                        .iter()
                        .any(|column| payload.contains(&column.name.as_str()))
                });
        }
        Ok(if reached {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    });
    reached
}

/// Returns whether `expr` contains any
/// [`datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr`].
fn physical_expr_has_dynamic_filter(
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) -> bool {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;

    let mut found = false;
    let _ = expr.apply(|node| {
        if (node.as_ref() as &dyn std::any::Any).is::<DynamicFilterPhysicalExpr>() {
            found = true;
            return Ok(TreeNodeRecursion::Stop);
        }
        Ok(TreeNodeRecursion::Continue)
    });
    found
}

/// Extracts pre-execution `(pruned_stats, pruned_bloom)` counts recorded on a
/// `VortexSource` before `DataSourceExec` runs.
fn extract_pre_pruned_metrics(
    metrics: &datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
) -> (usize, usize) {
    use datafusion::physical_plan::metrics::MetricValue;

    let mut pruned_stats = 0_usize;
    let mut pruned_bloom = 0_usize;
    for metric in metrics.clone_inner().iter() {
        if let MetricValue::PruningMetrics {
            name,
            pruning_metrics,
        } = metric.value()
        {
            if name == "row_groups_pruned_statistics" {
                pruned_stats = pruned_stats.saturating_add(pruning_metrics.pruned());
            } else if name == "row_groups_pruned_bloom_filter" {
                pruned_bloom = pruned_bloom.saturating_add(pruning_metrics.pruned());
            }
        }
    }
    (pruned_stats, pruned_bloom)
}

/// Restores pre-execution pruning metrics onto a freshly decoded `VortexSource`.
fn restore_pre_pruned_metrics(
    source: &dyn datafusion::datasource::physical_plan::FileSource,
    pruned_stats: usize,
    pruned_bloom: usize,
) {
    use datafusion::physical_plan::metrics::{MetricBuilder, MetricValue, PruningMetrics};

    if pruned_stats > 0 || pruned_bloom > 0 {
        let stats_pm = PruningMetrics::new();
        if pruned_stats > 0 {
            stats_pm.add_pruned(pruned_stats);
        }
        if pruned_bloom > 0 {
            stats_pm.add_matched(pruned_bloom);
        }
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_statistics".into(),
            pruning_metrics: stats_pm,
        });
    }
    if pruned_bloom > 0 {
        let bloom_pm = PruningMetrics::new();
        bloom_pm.add_pruned(pruned_bloom);
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_bloom_filter".into(),
            pruning_metrics: bloom_pm,
        });
    }
}
