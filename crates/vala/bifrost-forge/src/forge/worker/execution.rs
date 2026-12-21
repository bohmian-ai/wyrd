use super::{
    AdmittedRewrite, AttemptStart, CancellationToken, ClaimExecutionOutcome, ClaimStep,
    FencedAttempt, Forge, ForgeActiveTask, ForgeAttemptPool, ForgeAttemptState, ForgeClaimLimits,
    ForgeClaimStrategy, ForgeCompactionDispatch, ForgeCompactionOutcome, ForgeCompactionType,
    ForgeDispatchResult, ForgeError, ForgeExecutionStage, ForgePreparedTaskClaim,
    ForgeSettledAttempt, ForgeTaskClaim, ForgeTaskResult, ForgeTaskState, ForgeTaskStrategy,
    ForgeTasks, ForgeTelemetry, ForgeWorker, ForgeWorkerConfig, ForgeWorkerLoopHandles,
    ForgeWorkerReadinessGuard, Instant, LIVE_REWRITE_PARAMETER_KIND, NewForgeTask, OpenClaim,
    OpenedFrame, Value, idle_poll_interrupted, publish_worker_readiness, task_table_binding,
};
#[cfg(feature = "test-support")]
use super::{DataTenantId, ForgeLifecycleEvent, ForgeTaskTableIdentity, Ordering};
use crate::forge::{Arc, Duration, ForgeRoleReadiness, Uuid};

impl ForgeWorker {
    /// Constructs one bounded worker over an existing Forge dependency graph.
    ///
    /// # Errors
    ///
    /// Returns invalid configuration when worker or derived claim limits are
    /// zero or cannot fit their durable integer domains.
    pub fn new(
        forge: Arc<Forge>,
        config: ForgeWorkerConfig,
        owner: Uuid,
    ) -> Result<Self, ForgeError> {
        let config = config.validate()?;
        Ok(Self {
            #[cfg(feature = "test-support")]
            completion_observer: forge.core.completion_observer.clone(),
            tasks: ForgeTasks::new(forge.core.operator_pool.clone()),
            forge,
            owner,
            config,
            loop_handles: None,
            compaction_runtime: None,
            dispatched: Arc::default(),
        })
    }

    /// Selects the executor admitted compaction runners are spawned on.
    ///
    /// Composition hands the worker a [`tokio::runtime::Handle`] for the
    /// server-owned dedicated compaction runtime. Only admitted plan runners
    /// use it; claims, maintenance, reconciliation, and settlement stay on the
    /// ambient runtime, so a saturated rewrite cannot starve the loop that must
    /// settle it. A worker without one runs runners on the ambient runtime,
    /// which is what an embedded deployment and every direct fixture want.
    #[must_use]
    pub fn on_compaction_runtime(mut self, handle: tokio::runtime::Handle) -> Self {
        self.compaction_runtime = Some(handle);
        self
    }

    /// Closes readiness and stops in-flight runners without yielding.
    ///
    /// Direct execution and startup recovery run outside the event loop and
    /// therefore have no controls to close.
    pub(super) fn close_after_fatal(&self) {
        let Some(controls) = &self.loop_handles else {
            return;
        };
        publish_worker_readiness(&controls.readiness, false);
        controls.stop.cancel();
    }

    /// Arms one failure after maintenance task Prepared commits but before expiry terminal audit.
    #[cfg(feature = "test-support")]
    pub fn fail_after_maintenance_prepared_for_test(&self) {
        self.forge
            .core
            .fail_after_maintenance_prepared
            .store(true, Ordering::Release);
    }

    /// Returns this worker's stable claim-ownership identity.
    ///
    /// A test constructs a sibling worker with this identity so it can execute a
    /// claim this worker already took — the durable claim transitions fence on
    /// `claimed_by`/`attempt_id`, so a differently-owned worker would be
    /// rejected. It is the minimal seam that lets a boundary (for example a
    /// tightened Iceberg retry timeout carried only by the sibling's Forge)
    /// apply to execution without perturbing the setup that produced the claim.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn owner_for_test(&self) -> Uuid {
        self.owner
    }
    /// Drains this worker's recoverable work before it can become ready.
    ///
    /// This is everything that must succeed before a worker may advertise
    /// itself: a durable healthy-worker registration, and a complete recovery
    /// drain of every `Prepared` attempt and lapsed claim it already owns.
    /// Readiness is published by the caller only when this returns `true`.
    /// The start is logged with this worker's local admission bounds, which
    /// the composition derived from the node's effective CPU, so an operator
    /// can confirm the bounds a cgroup quota produced.
    ///
    /// # Errors
    ///
    /// Returns any settlement, reconciliation, audit, catalog, object-store, or
    /// SQL failure the recovery drain returns.
    ///
    /// Returns `Ok(false)` when shutdown was requested during recovery, so the
    /// caller returns without ever publishing readiness.
    pub(super) async fn start_and_drain(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer
            && observer.take_registration_failure()
        {
            return Err(ForgeError::Sql(vala_sql::SqlError::Conflict {
                detail: "injected Forge worker registration failure".to_owned(),
            }));
        }
        tracing::info!(
            worker = %self.owner,
            max_task_parallelism = self.config.max_task_parallelism,
            pending_task_parallelism = self.config.pending_task_parallelism,
            "Forge worker started"
        );
        // Readiness is recovery-gated. A Prepared attempt or a lapsed claim is
        // durable evidence a reader can already observe, so this worker
        // resolves all of it before advertising itself and taking new work.
        self.drain_recoverable_work(shutdown).await?;
        Ok(!shutdown.is_cancelled())
    }

    /// Runs the one worker event loop until shutdown stops claims and drains.
    ///
    /// A worker is a single mutable loop, not a pool: local compaction
    /// concurrency comes from its admission queue, so there is nothing to fan
    /// out into slots and no cross-slot error selection to make. Cancellation
    /// stops new claims immediately; admitted work observes the same token at
    /// its established safe boundaries before the loop returns.
    ///
    /// # Errors
    ///
    /// Returns the first failure the loop could not settle. Readiness is
    /// retracted before returning, so a worker that stopped — cleanly, by
    /// refusal, or by failure — never keeps advertising itself.
    ///
    /// # Cancellation
    ///
    /// Cancellation retracts readiness, stops admitting new work, and drains
    /// what is already admitted before returning `Ok(())`.
    pub async fn run(
        mut self,
        shutdown: CancellationToken,
        readiness: ForgeRoleReadiness,
    ) -> Result<(), ForgeError> {
        // Cleared on every exit, so a worker that stopped — cleanly, by
        // quarantine, or by failure — never keeps advertising itself.
        let _readiness = ForgeWorkerReadinessGuard(readiness.clone());
        if !self.start_and_drain(&shutdown).await? {
            return Ok(());
        }
        publish_worker_readiness(&readiness, true);
        let stop = shutdown.child_token();
        self.loop_handles = Some(ForgeWorkerLoopHandles {
            readiness: readiness.clone(),
            stop: stop.clone(),
        });
        // Boxed because the loop's per-claim execution arms are large enough
        // that inlining the whole state machine here overflows a default task
        // stack in debug builds.
        let outcome = Box::pin(self.run_event_loop(stop)).await;
        if let Err(error) = outcome {
            publish_worker_readiness(&readiness, false);
            tracing::error!(worker = %self.owner, error = %error, "Forge worker stopped after it could not settle its work");
            return Err(error);
        }
        // Pairs with the start event so an operator can tell a worker that
        // drained cleanly from one that vanished.
        tracing::info!(worker = %self.owner, "Forge worker stopped");
        Ok(())
    }

    /// Resolves every durable attempt left unsettled before this worker starts.
    ///
    /// Reclaims lapsed claims and reconciles Prepared attempts until the durable
    /// predicate reports nothing recoverable. Ready and retryable demand is not
    /// recovery — the slots claim it once they start — so this terminates.
    ///
    /// # Errors
    ///
    /// Returns the SQL, reconciliation, settlement, or audit failures
    /// recovery itself raises. Each leaves durable state this owner cannot
    /// account for, so the worker must not become ready.
    ///
    /// # Cancellation
    ///
    /// Cancellation returns early with recovery incomplete and readiness
    /// unpublished, leaving the remaining attempts for a later owner.
    pub(super) async fn drain_recoverable_work(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let claim_limits = self.claim_limits()?;
        while !shutdown.is_cancelled() {
            // Reclaim is paged, so a single call can leave lapsed attempts
            // behind. Draining until one page comes back short is what makes
            // the predicate below an answer about the whole queue rather than
            // about one page of it.
            loop {
                if shutdown.is_cancelled() {
                    return Ok(());
                }
                let reclaimed = self
                    .reclaim_expired_attempts(claim_limits.max_active_per_tenant)
                    .await?;
                if reclaimed.len() < claim_limits.max_active_per_tenant as usize {
                    break;
                }
            }
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let reconciled = self.reconcile_one_prepared(claim_limits, shutdown).await?;
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let cleaned = self
                .execute_one_recoverable_cleanup(claim_limits, shutdown)
                .await?;
            #[cfg(feature = "test-support")]
            if let Some(observer) = &self.completion_observer
                && observer.take_recovery_predicate_failure()
            {
                return Err(ForgeError::Sql(vala_sql::SqlError::Conflict {
                    detail: "injected Forge worker registration failure".to_owned(),
                }));
            }
            if !self
                .tasks
                .has_recoverable_work(self.owner)
                .await
                .map_err(ForgeError::Sql)?
            {
                return Ok(());
            }
            if !reconciled && !cleaned {
                // Something is unresolved that this pass could not claim: a
                // deferred cursor waiting on its own timing gates, or an
                // attempt this owner holds whose lease has not lapsed yet. The
                // wait is cancellation-aware so shutdown never has to outlast
                // a lease, and it replaces what would otherwise be a hot spin
                // against Postgres before any slot exists.
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }
        Ok(())
    }

    /// Claims and settles one currently eligible recoverable cleanup cursor.
    ///
    /// An unowned cleanup row carrying evidence is residue: an earlier attempt
    /// deleted objects and checkpointed a scan it never finished. Recovery runs
    /// it through the ordinary execution path and records the result through
    /// the same settled-result path as the event loop, so a
    /// resumed cursor is traced, observed, and counted like any other attempt.
    /// A durably settled non-success is progress rather than a recovery failure
    /// and the caller simply asks the predicate again.
    ///
    /// Returns whether a cursor was claimed at all, which is what tells the
    /// drain loop apart from a pass that made no progress and must wait.
    ///
    /// # Errors
    ///
    /// Returns the SQL, execution, settlement, or audit failure the attempt
    /// raised. Each leaves durable state this owner cannot account for, so the
    /// worker must not become ready.
    ///
    /// # Cancellation
    ///
    /// Cancellation is observed at [`Self::execute_claim`]'s existing safe
    /// boundaries and leaves the cursor durable for a later owner.
    pub(super) async fn execute_one_recoverable_cleanup(
        &self,
        claim_limits: ForgeClaimLimits,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let Some(claim) = self
            .tasks
            .claim_recoverable_cleanup(self.owner, claim_limits)
            .await
            .map_err(ForgeError::Sql)?
        else {
            return Ok(false);
        };
        #[cfg(feature = "test-support")]
        let (task_id, strategy) = (claim.task_id, claim.strategy.clone());
        #[cfg(feature = "test-support")]
        let (tenant, table) = (claim.data_tenant_id, claim.table_ref.table.clone());
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.record_lifecycle(ForgeLifecycleEvent::Claimed {
                task_id,
                worker_id: self.owner,
            });
        }
        // Either healthy boolean is progress: a settled refusal or retry is a
        // durable result, and the predicate decides whether more remains.
        // Boxed for the same reason the event loop is: execution nests deeply, and
        // holding that whole state machine inline inside the startup drain
        // pushes the composed server future past rustc's layout-query budget.
        let result = Box::pin(self.execute_claim(claim, shutdown)).await;
        #[cfg(feature = "test-support")]
        self.observe_settled_claim(task_id, (tenant, &table), &strategy, &result)
            .await;
        result?;
        Ok(true)
    }

    /// Reclaims expired durable attempts.
    ///
    /// A reclaimed leader-dispatched attempt closes as cancelled, and is
    /// reported Failed so the leader reschedules its table at once, as
    /// `RisingWave` cancels an expired compactor's tasks; a lost report is
    /// covered by the leader's report deadline.
    ///
    /// # Errors
    /// Returns SQL errors from the bounded operator reclaim or the dispatch
    /// read.
    pub(super) async fn reclaim_expired_attempts(
        &self,
        cap: u32,
    ) -> Result<Vec<(Uuid, Uuid)>, ForgeError> {
        let reclaimed = self
            .tasks
            .reclaim_expired_attempts(cap)
            .await
            .map_err(ForgeError::Sql)?;
        if reclaimed.is_empty() {
            return Ok(reclaimed);
        }
        let task_ids: Vec<Uuid> = reclaimed.iter().map(|(task_id, _)| *task_id).collect();
        for (tenant, table, task_id) in self
            .tasks
            .cancelled_dispatches(&task_ids)
            .await
            .map_err(ForgeError::Sql)?
        {
            let dispatch = ForgeCompactionDispatch {
                task_id,
                key: crate::forge::ForgeTableKey { tenant, table },
                branch: crate::forge::scribe_promotion::PROMOTION_BRANCH.to_owned(),
                // A report carries only the key and task id.
                compaction_type: ForgeCompactionType::default(),
            };
            self.report_dispatch(&dispatch, ForgeCompactionOutcome::Failed)
                .await;
        }
        Ok(reclaimed)
    }

    /// Reclaims expired attempts through the production worker owner in tests.
    ///
    /// # Errors
    ///
    /// Returns the production SQL failure.
    #[cfg(feature = "test-support")]
    pub async fn reclaim_expired_attempts_for_test(
        &self,
        cap: u32,
    ) -> Result<Vec<(Uuid, Uuid)>, ForgeError> {
        self.reclaim_expired_attempts(cap).await
    }

    /// Claims and executes work serially for one bounded pool slot.
    ///
    /// This slot owns pre-execution release, while [`Self::execute_claim`] owns
    /// in-execution settlement before terminal telemetry. Two windows drain a
    /// just-claimed task to `retryable` through
    /// [`Self::release_cancelled_claim`] so a clean shutdown drives
    /// `forge_active_claims` to zero: the pre-execution window, when shutdown is
    /// observed after a claim is taken but before execution begins; and the
    /// in-execution window, when [`Self::execute_claim`] returns
    /// [`ForgeError::Shutdown`] because a pre-effect checkpoint fired before any
    /// durable side effect. Both cases performed no durable work, so a successor
    /// reclaims the released task losslessly. A post-effect cancellation instead
    /// returns [`ForgeError::ShutdownRetained`] and is left here for
    /// lease-expiry recovery, never released. Settling
    /// before telemetry ensures the task span reflects authoritative SQL state.
    ///
    /// # Errors
    ///
    /// Returns only failures that make a further claim by this owner unsafe:
    /// configuration, durable settlement, audit, SQL, reconciliation, claim, and
    /// cancellation-release failures. Each leaves durable state that no longer
    /// describes what this owner did, so the loop stops rather than claiming
    /// again. An execution failure this attempt durably settled is not one of
    /// them: it stays a healthy exit that permits the next claim. Neither is a
    /// loop read the database never answered: reclaim, the recovery claim, the
    /// unattended-authority question, and the fair claim back off through
    /// [`Self::answered`] with readiness retracted, and the next turn retries.
    ///
    /// # Cancellation
    ///
    /// Every exit, including a failure, first joins every plan runner and
    /// claim heartbeat this loop spawned, so a stopped loop leaves no task of
    /// its own behind.
    pub(super) async fn run_event_loop(
        &mut self,
        shutdown: CancellationToken,
    ) -> Result<(), ForgeError> {
        // One FIFO, one attempt map, and one completion channel for the whole
        // worker. Constructing them here rather than per attempt is what makes
        // the parallelism and memory budgets describe this worker's real load:
        // two tasks claimed a moment apart compete for the same room, in the
        // order their plans were offered.
        let mut pool = ForgeAttemptPool::new(&self.config);
        // Boxed for the same layout-depth reason `run` boxes this loop.
        let outcome = Box::pin(self.drive_event_loop(&mut pool, shutdown.clone())).await;
        shutdown.cancel();
        Self::join_spawned(&mut pool).await;
        outcome
    }

    /// Joins every task the event loop spawned and still holds.
    ///
    /// Called with the loop's stop token already cancelled. Running plans
    /// observe it at their safe boundaries and send their one completion; each
    /// completion is recorded so the attempt it drains can be joined. Every
    /// attempt left in the pool then has its claim heartbeat joined; the
    /// heartbeat exits because its operation token is a child of the cancelled
    /// stop token. Nothing is settled here: whatever an unsettled attempt left
    /// durable is recovered by the next owner's startup drain.
    ///
    /// # Cancellation
    ///
    /// Waits for each running plan to reach a safe boundary, exactly as a clean
    /// shutdown does; a plan that never completes holds this join.
    pub(super) async fn join_spawned(pool: &mut ForgeAttemptPool) {
        let mut drained = Vec::new();
        while pool.attempts.values().any(|state| state.running > 0) {
            let Some(completion) = pool.completion_rx.recv().await else {
                break;
            };
            match Self::record_plan_completion(pool, completion) {
                Ok(Some(state)) => drained.push(state),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "Forge plan completion could not be recorded while joining a stopped loop");
                }
            }
        }
        drained.extend(pool.attempts.drain().map(|(_, state)| state));
        for state in drained {
            if let Err(error) = state.fenced.heartbeat.await {
                tracing::warn!(error = %error, "Forge claim heartbeat failed to join while stopping the loop");
            }
        }
    }

    /// Runs the event loop body over the worker's one attempt pool.
    ///
    /// # Errors
    ///
    /// Returns the failures documented on [`Self::run_event_loop`].
    pub(super) async fn drive_event_loop(
        &mut self,
        pool: &mut ForgeAttemptPool,
        shutdown: CancellationToken,
    ) -> Result<(), ForgeError> {
        let claim_limits = self.claim_limits()?;
        // One worker owns exactly one maintenance execution position, and it is
        // outside the compaction queue: maintenance strategies are tried first
        // on every pass so a ready snapshot expiry is never starved behind
        // compaction backlog.
        let reserved_maintenance = true;
        let mut next_pull = Instant::now();
        loop {
            let stranded = self.start_fitting_plans(pool, &shutdown);
            for state in stranded {
                self.settle_or_release_attempt(state, &shutdown).await?;
            }
            if shutdown.is_cancelled() {
                if self.drain_stopping_pool(pool, &shutdown).await? {
                    return Ok(());
                }
                continue;
            }
            let reclaimed = self
                .reclaim_expired_attempts(claim_limits.max_active_per_tenant)
                .await;
            if self.answered(reclaimed, pool, &shutdown).await?.is_none() {
                continue;
            }
            // Checked immediately before each durable claim so a stop signal
            // lands before this loop takes new work.
            if shutdown.is_cancelled() {
                continue;
            }
            let prepared = self.claim_prepared(claim_limits).await;
            match self.answered(prepared, pool, &shutdown).await? {
                Some(Some(prepared)) => {
                    if self.reconcile_claimed_prepared(prepared, &shutdown).await? {
                        continue;
                    }
                }
                Some(None) => {}
                None => continue,
            }
            if shutdown.is_cancelled() {
                continue;
            }
            // Completions that are already waiting are taken before any new
            // authority is acquired, so the budget a finished plan freed is the
            // budget the pull calculation below sees.
            self.settle_ready_completions(pool, &shutdown).await?;
            // Readiness is asserted after every drained attempt above finished
            // its durable settlement or release, and only while this worker is
            // not stopping.
            if shutdown.is_cancelled() {
                continue;
            }
            if !self.advertise_readiness(pool, &shutdown).await? {
                continue;
            }
            if self.free_pull_room(pool) == 0 {
                // No running parallelism remains, so this turn acquires no
                // authority at all. Waiting plans keep their pending
                // reservation; it does not authorize a pull.
                Box::pin(self.await_loop_event(pool, None, &shutdown)).await?;
                continue;
            }
            let Some(claimed) = self
                .pull_claimed_tasks(
                    pool,
                    claim_limits,
                    reserved_maintenance,
                    &mut next_pull,
                    &shutdown,
                )
                .await?
            else {
                return Ok(());
            };
            if claimed > 0 {
                continue;
            }
            if pool.is_idle() {
                if idle_poll_interrupted(&shutdown).await {
                    return Ok(());
                }
                continue;
            }
            // Nothing to claim while this worker still holds work: waiting on a
            // running plan is the idle wait, because polling for new work on a
            // timer would delay the settlement that frees its budget. The one
            // timer is the leader pull, which this worker has room for.
            Box::pin(self.await_loop_event(pool, Some(next_pull), &shutdown)).await?;
        }
    }

    /// Publishes readiness only while this owner tends every claim it holds.
    ///
    /// Returns `true` when the loop may take new authority this turn, and
    /// `false` when the unattended-authority question went unanswered or this
    /// owner holds a claim no attempt is tending.
    ///
    /// # Errors
    ///
    /// Returns the failures of [`Self::answered`] and of the progress wait.
    pub(super) async fn advertise_readiness(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let unattended = self.holds_unattended_authority(pool).await;
        let Some(unattended) = self.answered(unattended, pool, shutdown).await? else {
            return Ok(false);
        };
        if unattended {
            // This owner released an attempt it could not account for: the
            // task is still Running under its name, its operation is still
            // Prepared, and its claim is owned until the lease lapses.
            // Advertising ready here would offer an operator and a gateway
            // a worker whose own publication is unreconciled, so the bit is
            // retracted and no new task, maintenance, or plan authority is
            // taken. Attempts already admitted keep draining: they are
            // attended work with owners that can still settle them.
            self.publish_readiness(false);
            self.wait_for_progress(pool, shutdown).await?;
            return Ok(false);
        }
        self.publish_readiness(true);
        Ok(true)
    }

    /// Advances a stopping worker's pool by at most one plan completion.
    ///
    /// A stopped worker still owns the plans it started: their publications
    /// are durable and their attempts hold leases and operations only this
    /// owner can settle. It waits only for those plans and runs no
    /// reconciliation pass: nothing it could learn now may be written
    /// durably, and the successor owns that proof.
    ///
    /// Returns `true` once the pool holds nothing this owner must still settle.
    ///
    /// # Errors
    ///
    /// Returns the completion-recording and settlement failures of the drained
    /// attempt.
    pub(super) async fn drain_stopping_pool(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        if pool.is_idle() {
            return Ok(true);
        }
        if !pool.has_plans_in_flight() {
            // An attempt leaves the map as soon as it drains, so a pool with
            // nothing in flight and nothing idle cannot exist.
            return Ok(true);
        }
        if let Some(completion) = pool.completion_rx.recv().await
            && let Some(state) = Self::record_plan_completion(pool, completion)?
        {
            self.settle_or_release_attempt(state, shutdown).await?;
        }
        Ok(false)
    }

    /// Records and settles every plan completion already waiting on the pool.
    ///
    /// # Errors
    ///
    /// Returns the completion-recording and settlement failures of a drained
    /// attempt.
    pub(super) async fn settle_ready_completions(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        while let Ok(completion) = pool.completion_rx.try_recv() {
            if let Some(state) = Self::record_plan_completion(pool, completion)? {
                self.settle_or_release_attempt(state, shutdown).await?;
            }
        }
        Ok(())
    }

    /// Claims and admits tasks for one pull turn, up to this worker's free room.
    ///
    /// Durable work already queued in SQL (maintenance and retries) is taken
    /// first through the fair claim. What room remains is offered to the
    /// leader as one capacity pull, at most once per
    /// [`ForgeWorkerConfig::pull_interval`]: `min(max_task_parallelism -
    /// running parallelism, 4)` table-level tasks, as `RisingWave`'s compactor
    /// requests. The pull budget is recomputed after every admitted task, so a
    /// task that filled the queue ends the turn. Each leader pull logs, at
    /// debug, how many tasks it requested and how many the leader returned.
    ///
    /// Returns the number of tasks started, or `None` when a stop signal or a
    /// test-support abandonment ended this worker's loop.
    ///
    /// # Errors
    ///
    /// Returns the SQL, planning, settlement, audit, and lease failures the
    /// claim and its episode raise.
    pub(super) async fn pull_claimed_tasks(
        &self,
        pool: &mut ForgeAttemptPool,
        claim_limits: ForgeClaimLimits,
        reserved_maintenance: bool,
        next_pull: &mut Instant,
        shutdown: &CancellationToken,
    ) -> Result<Option<u32>, ForgeError> {
        let mut pending_pull_task_count = self.free_pull_room(pool);
        let mut claimed = 0_u32;
        while pending_pull_task_count > 0 {
            let claim = self
                .claim_next(claim_limits, reserved_maintenance)
                .await
                .map_err(ForgeError::Sql);
            // The claims this turn already started are admitted work; only the
            // unanswered claim is retried.
            let Some(claim) = self.answered(claim, pool, shutdown).await? else {
                return Ok(Some(claimed));
            };
            let Some(claim) = claim else {
                break;
            };
            claimed += 1;
            if self.start_claim(claim, pool, shutdown).await?.is_none() {
                return Ok(None);
            }
            // This claim consumed one unit of the turn's allowance, and the
            // remainder is clamped to the room recomputed after its plans were
            // offered. Consuming the unit is what bounds one turn to four
            // tasks even when no plan has started yet.
            pending_pull_task_count = pending_pull_task_count
                .saturating_sub(1)
                .min(self.free_pull_room(pool));
        }
        if pending_pull_task_count == 0 || Instant::now() < *next_pull || shutdown.is_cancelled() {
            return Ok(Some(claimed));
        }
        *next_pull = Instant::now() + self.config.pull_interval;
        let dispatches = match self
            .forge
            .pull_compaction(usize::try_from(pending_pull_task_count).unwrap_or(usize::MAX))
            .await
        {
            Ok(dispatches) => dispatches,
            Err(error) => {
                tracing::warn!(worker = %self.owner, error = %error, "Forge compaction pull failed; retrying at the next pull");
                Vec::new()
            }
        };
        tracing::debug!(
            worker = %self.owner,
            requested = pending_pull_task_count,
            returned = dispatches.len(),
            "Forge compaction pull"
        );
        let mut dispatches = dispatches.into_iter();
        while let Some(dispatch) = dispatches.next() {
            match self
                .admit_dispatch(dispatch, pool, claim_limits, shutdown)
                .await?
            {
                Some(true) => claimed += 1,
                Some(false) => {}
                None => {
                    for undelivered in dispatches {
                        self.report_dispatch(&undelivered, ForgeCompactionOutcome::NotStarted)
                            .await;
                    }
                    return Ok(None);
                }
            }
        }
        Ok(Some(claimed))
    }

    /// Returns how many tasks one pull may request now.
    ///
    /// `RisingWave`'s formula: running parallelism still free, capped at four.
    /// Waiting plans have their own pending budget and do not reduce it.
    pub(super) fn free_pull_room(&self, pool: &ForgeAttemptPool) -> u32 {
        (self.config.max_task_parallelism - pool.queue.running_parallelism_sum()).min(4)
    }

    /// Opens and starts one durable claim, from the fair claim or a dispatch.
    ///
    /// Returns `None` when a stop signal or a test-support abandonment ended
    /// this worker's loop before the claim started.
    ///
    /// # Errors
    ///
    /// Returns the slot-fatal failures of the claim's episode.
    pub(super) async fn start_claim(
        &self,
        claim: ForgeTaskClaim,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<Option<()>, ForgeError> {
        let started = Instant::now();
        let active = Self::metric_strategy(&claim.strategy)
            .map(|strategy| self.forge.core.telemetry.active_task(strategy));
        #[cfg(feature = "test-support")]
        let task_id = claim.task_id;
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.record_lifecycle(ForgeLifecycleEvent::Claimed {
                task_id,
                worker_id: self.owner,
            });
        }
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.pause_after_claim_for_test().await;
            if observer.abandon_claim_for_test(&claim, self.owner) {
                return Ok(None);
            }
        }
        if shutdown.is_cancelled() {
            self.release_claim_at_shutdown(&claim, started).await?;
            return Ok(None);
        }
        #[cfg(feature = "test-support")]
        let (strategy, tenant, table) = (
            claim.strategy.clone(),
            claim.data_tenant_id,
            claim.table_ref.table.clone(),
        );
        let open = Self::open_claim_episode(claim, started, active);
        match self.begin_claim_episode(open, shutdown, pool).await {
            // The attempt's plans are on the queue; it settles when they drain.
            ClaimStep::Admitted => {}
            ClaimStep::Closed(result) => {
                #[cfg(feature = "test-support")]
                self.observe_settled_claim(task_id, (tenant, &table), &strategy, &result)
                    .await;
                result?;
            }
        }
        Ok(Some(()))
    }

    /// Returns the physical compaction type a rewrite claim plans with.
    ///
    /// A leader dispatch carries its table's type in the attempt parameters;
    /// a claim without one plans small files, the strategy it names.
    pub(super) fn claim_compaction_type(claim: &ForgeTaskClaim) -> ForgeCompactionType {
        claim
            .plan
            .parameters
            .get("compaction_type")
            .and_then(Value::as_str)
            .and_then(|raw| ForgeCompactionType::parse(raw).ok())
            .unwrap_or(ForgeCompactionType::SmallFiles)
    }

    /// Turns one leader dispatch into this worker's own claimed attempt.
    ///
    /// The worker loads the current table and binds the attempt to its head:
    /// every live data file is the attempt's input bound, and the managed
    /// planner chooses the files to rewrite from that same head when the
    /// attempt runs. A table with no live data reports success without a
    /// rewrite. A table that already has an active or queued attempt reports
    /// the dispatch not started, so the leader keeps its commits and offers
    /// it again on a later pull.
    ///
    /// Returns `Some(true)` when an attempt started, `Some(false)` when the
    /// dispatch was answered without one, and `None` when the worker stopped.
    ///
    /// # Errors
    ///
    /// Returns the SQL failure recording the attempt and the slot-fatal
    /// failures of its episode.
    pub(super) async fn admit_dispatch(
        &self,
        dispatch: ForgeCompactionDispatch,
        pool: &mut ForgeAttemptPool,
        claim_limits: ForgeClaimLimits,
        shutdown: &CancellationToken,
    ) -> Result<Option<bool>, ForgeError> {
        if shutdown.is_cancelled() {
            self.report_dispatch(&dispatch, ForgeCompactionOutcome::NotStarted)
                .await;
            return Ok(None);
        }
        let task = match self.dispatch_envelope(&dispatch).await {
            Ok(Some(task)) => task,
            Ok(None) => {
                self.report_dispatch(&dispatch, ForgeCompactionOutcome::Succeeded)
                    .await;
                return Ok(Some(false));
            }
            Err(error) => {
                tracing::warn!(task_id = %dispatch.task_id, table = %dispatch.key.table.table, error = %error, "Forge could not load a dispatched table");
                self.report_dispatch(&dispatch, ForgeCompactionOutcome::Failed)
                    .await;
                return Ok(Some(false));
            }
        };
        let claimed = self
            .tasks
            .insert_claimed(
                dispatch.task_id,
                &task,
                self.owner,
                claim_limits.lease_seconds,
            )
            .await;
        let claim = match claimed {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                self.report_dispatch(&dispatch, ForgeCompactionOutcome::NotStarted)
                    .await;
                return Ok(Some(false));
            }
            Err(error) => {
                self.report_dispatch(&dispatch, ForgeCompactionOutcome::NotStarted)
                    .await;
                return Err(ForgeError::Sql(error));
            }
        };
        ForgeTelemetry::record_task_created(task.strategy);
        self.dispatched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dispatch.task_id, dispatch);
        Ok(self
            .start_claim(claim, pool, shutdown)
            .await?
            .map(|()| true))
    }

    /// Builds the attempt envelope for one dispatched table from its head.
    ///
    /// Returns `None` when the table has no snapshot or no live data file.
    ///
    /// # Errors
    ///
    /// Returns the binding, catalog and manifest-read failures.
    pub(super) async fn dispatch_envelope(
        &self,
        dispatch: &ForgeCompactionDispatch,
    ) -> Result<Option<NewForgeTask>, ForgeError> {
        let binding = task_table_binding(
            dispatch.key.tenant,
            dispatch.key.tenant,
            &dispatch.key.table,
        )?;
        let table = self.forge.load_table(&binding.table_ident()).await?;
        let Some(snapshot) = table.metadata().current_snapshot() else {
            return Ok(None);
        };
        let manifests = table
            .manifest_list_reader(snapshot)
            .load()
            .await
            .map_err(ForgeError::Catalog)?;
        let mut live = std::collections::BTreeMap::new();
        for manifest_file in manifests.entries() {
            let manifest = manifest_file
                .load_manifest(table.file_io())
                .await
                .map_err(ForgeError::Catalog)?;
            for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
                let file = entry.data_file();
                if file.content_type() == iceberg::spec::DataContentType::Data {
                    live.insert(file.file_path().to_owned(), file.file_size_in_bytes());
                }
            }
        }
        if live.is_empty() {
            return Ok(None);
        }
        let bytes = live.values().copied().fold(0_u64, u64::saturating_add);
        let plan = vala_sql::row_types::forge_tasks::ForgeTaskPlan {
            version: vala_sql::row_types::forge_tasks::FORGE_TASK_PAYLOAD_VERSION,
            inputs: live.into_keys().collect(),
            parameters: serde_json::json!({
                "kind": LIVE_REWRITE_PARAMETER_KIND,
                "compaction_type": dispatch.compaction_type.as_str(),
                // The leader's task id makes each dispatch its own plan
                // identity, so the leader's retry of an unchanged head is a new
                // attempt rather than a duplicate of the closed one.
                "dispatch": dispatch.task_id.to_string(),
            }),
        };
        Ok(Some(NewForgeTask {
            data_tenant_id: dispatch.key.tenant,
            table_ref: dispatch.key.table.clone(),
            strategy: ForgeTaskStrategy::SmallFiles,
            base_snapshot_id: snapshot.snapshot_id(),
            plan_hash: crate::forge::planner::plan_hash(&plan)?,
            estimates: vala_sql::row_types::forge_tasks::ForgeTaskEstimates {
                files: u32::try_from(plan.inputs.len()).unwrap_or(u32::MAX),
                bytes: bytes.max(1),
            },
            plan,
            ready_at: None,
        }))
    }

    /// Reports one dispatch's outcome to the leader; failures are logged.
    ///
    /// A lost report costs nothing durable: the leader's report deadline
    /// makes the table eligible again.
    pub(super) async fn report_dispatch(
        &self,
        dispatch: &ForgeCompactionDispatch,
        outcome: ForgeCompactionOutcome,
    ) {
        if let Err(error) = self.forge.report_compaction(dispatch, outcome).await {
            tracing::warn!(task_id = %dispatch.task_id, ?outcome, error = %error, "Forge compaction report was not delivered");
        }
    }

    /// Waits for the next plan completion, stop signal, or due pull.
    ///
    /// This is the loop's only wait once it holds work. A completion is
    /// recorded and, when it drained its attempt, settled or released; a stop
    /// signal or the `pull_at` instant (when this worker has room to pull)
    /// returns so the caller re-reads its state.
    ///
    /// # Errors
    ///
    /// Returns the invariant, settlement, audit, SQL, and lease-release
    /// failures the recorded completion raises.
    pub(super) async fn await_loop_event(
        &self,
        pool: &mut ForgeAttemptPool,
        pull_at: Option<Instant>,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let pull_due = async {
            match pull_at {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        let completion = tokio::select! {
            () = shutdown.cancelled() => None,
            () = pull_due => None,
            completion = pool.completion_rx.recv() => completion,
        };
        if let Some(completion) = completion
            && let Some(state) = Self::record_plan_completion(pool, completion)?
        {
            self.settle_or_release_attempt(state, shutdown).await?;
        }
        Ok(())
    }

    /// Leaves one unresolved attempt's Prepared authority for durable recovery.
    ///
    /// An owner writes nothing durable for an attempt it cannot account for:
    /// no retry, no failure, no success, no planning demand, and no terminal
    /// audit. It closes only what is local — the heartbeat, which stops renewing
    /// the claim — and leaves the task `Running` with its operation `Prepared`,
    /// which is
    /// exactly the state a killed process leaves behind. Recovery is therefore
    /// one path, not two: the durable trio of a `Running` task, a `Prepared`
    /// operation, and a lapsed claim lease is what the next owner's table-wide
    /// reconciliation pass classifies, whether this worker exited cleanly, was
    /// killed, or simply lost one commit response and kept running.
    ///
    /// A leader dispatch behind the attempt is reported failed, which is volatile
    /// leader state rather than a durable write: the table becomes due again
    /// instead of waiting out its report deadline, and its re-dispatch is not
    /// started while this task's durable row still holds the table.
    ///
    /// A heartbeat join failure is logged rather than returned: nothing durable
    /// depends on it, and the unrenewed claim lapses on its own TTL.
    pub(super) async fn release_unresolved_attempt(&self, state: ForgeAttemptState) {
        let ForgeAttemptState {
            open,
            fenced,
            shared,
            ..
        } = state;
        let task_id = open.claim.task_id;
        let FencedAttempt {
            operation_stop,
            heartbeat,
            ..
        } = fenced;
        operation_stop.cancel();
        self.join_released_heartbeat(task_id, heartbeat).await;
        let dispatch = self
            .dispatched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&task_id);
        if let Some(dispatch) = dispatch {
            self.report_dispatch(&dispatch, ForgeCompactionOutcome::Failed)
                .await;
        }
        // The one final snapshot of what this attempt may have written is read
        // before its shared context is dropped, so a successor's operator has
        // the object names even though nothing durable is settled here. The
        // exact ordered paths are what the ambiguous-commit runbook asks for,
        // so they are rendered, not counted: a sibling that produced an object
        // before Prepared has no other record of it.
        let possible_outputs = shared.rewrite.possible_outputs();
        tracing::warn!(
            worker = %self.owner,
            task_id = %task_id,
            possible_output_count = possible_outputs.len(),
            possible_outputs = ?possible_outputs,
            "Forge released an unresolved attempt for table-wide takeover"
        );
        drop(shared);
        drop(open);
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.record_released_attempt_for_test(task_id);
        }
    }

    /// Joins a released attempt's claim heartbeat, logging how it ended.
    ///
    /// Nothing durable depends on the join, and an unrenewed claim lapses on
    /// its own TTL, so neither failure is returned.
    pub(super) async fn join_released_heartbeat(
        &self,
        task_id: Uuid,
        heartbeat: tokio::task::JoinHandle<Result<(), ForgeError>>,
    ) {
        match heartbeat.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(
                worker = %self.owner, task_id = %task_id, error = %error,
                "Forge claim heartbeat ended before its unresolved attempt was released"
            ),
            Err(error) => tracing::warn!(
                worker = %self.owner, task_id = %task_id, error = %error,
                "Forge claim heartbeat did not join at shutdown"
            ),
        }
    }

    /// Reports whether this owner holds durable authority no attempt is tending.
    ///
    /// The pool's keys are the tasks this loop is still executing, so they are
    /// the exclusion the durable predicate needs to tell ordinary in-flight
    /// work apart from a released attempt's residue. Losing that set — a kill,
    /// a restart — is not a loss of correctness state: the successor holds no
    /// attempts, so the same predicate simply reports every pre-terminal row
    /// this owner still holds, which is what startup recovery already drains.
    ///
    /// # Errors
    ///
    /// Returns the SQL failure the predicate raised. The answer gates readiness
    /// and new claims, so an unanswered question is never read as "nothing
    /// unresolved": the loop stops, or backs off without claiming when the
    /// database could not be reached.
    pub(super) async fn holds_unattended_authority(
        &self,
        pool: &ForgeAttemptPool,
    ) -> Result<bool, ForgeError> {
        let attended: Vec<Uuid> = pool.attempts.keys().copied().collect();
        self.tasks
            .has_unattended_work(self.owner, &attended)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Waits for whichever progress this loop is able to make next.
    ///
    /// A worker holding attempts waits on their completions, because a poll
    /// timer would only delay the settlement that frees its budget. An idle
    /// worker has nothing to be woken by, so it waits out a short interval and
    /// re-reads durable state at the top of the loop.
    ///
    /// # Errors
    ///
    /// Returns the settlement, audit, SQL, and lease-release failures a
    /// recorded completion raises.
    pub(super) async fn wait_for_progress(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        if pool.is_idle() {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            return Ok(());
        }
        Box::pin(self.await_loop_event(pool, None, shutdown)).await
    }

    /// Passes through one loop read's answer, or backs off when the
    /// database could not answer it.
    ///
    /// Reclaim, the recovery claim, the unattended-authority question, and
    /// the fair claim either answer or roll back, so a statement that never
    /// reached the database leaves nothing to account for. Such a failure
    /// retracts readiness, waits through [`Self::wait_for_progress`], and
    /// returns `None` so the loop re-reads durable state; readiness returns
    /// with the next turn that answers. Any other failure still stops the
    /// loop.
    ///
    /// # Errors
    ///
    /// Returns the read's error unless
    /// [`ForgeError::is_database_unavailable`] holds, and the settlement
    /// failures a completion recorded during the wait raises.
    pub(super) async fn answered<T>(
        &self,
        read: Result<T, ForgeError>,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<Option<T>, ForgeError> {
        match read {
            Ok(answer) => Ok(Some(answer)),
            Err(error) if error.is_database_unavailable() => {
                tracing::warn!(worker = %self.owner, error = %error, "Forge worker could not reach the database; backing off");
                ForgeTelemetry::record_worker_backoff();
                self.publish_readiness(false);
                self.wait_for_progress(pool, shutdown).await?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Publishes this loop's readiness, when it is running under a role handle.
    ///
    /// The loop is the only readiness decider, so retracting the bit while this
    /// worker is stopping is what keeps a gateway from routing new work to an
    /// owner that will not claim it.
    pub(super) fn publish_readiness(&self, ready: bool) {
        if let Some(handles) = &self.loop_handles {
            publish_worker_readiness(&handles.readiness, ready);
        }
    }

    /// Drains one claim this owner took as shutdown was signalled.
    ///
    /// A fair claim is released back to `retryable` so a stopping worker leaves
    /// no task owned by a process that will never run it. A leader-dispatched
    /// claim instead stays owned by the pull/report protocol: its bookkeeping
    /// is removed here exactly once, the row closes as `cancelled` through
    /// [`Self::close_dispatched`] so no fair claim can give it a second owner,
    /// and the leader receives one `NotStarted` report, `RisingWave`'s failed
    /// send, which keeps every pending commit due. A dispatched row that
    /// already left this attempt commits nothing and sends no report: its
    /// current owner, or the reclaim that cancelled it, reports instead. The
    /// episode is observed either way so its duration is not lost.
    ///
    /// # Errors
    ///
    /// Returns the release or close failure, which leaves the claim for
    /// lease-expiry recovery (whose reclaim reports a dispatched row to the
    /// leader) and stops this owner.
    pub(super) async fn release_claim_at_shutdown(
        &self,
        claim: &ForgeTaskClaim,
        started: Instant,
    ) -> Result<(), ForgeError> {
        let task_id = claim.task_id;
        let dispatch = self
            .dispatched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&task_id);
        let released = match (claim.attempt_id, dispatch.is_some()) {
            (Some(attempt), true) => {
                self.close_dispatched(claim, attempt, &ForgeError::Shutdown)
                    .await
            }
            (Some(attempt), false) => self
                .release_cancelled_claim(task_id, attempt)
                .await
                .map(|released| released.then_some(ForgeTaskResult::Retry)),
            (None, _) => Ok(None),
        };
        if let Err(error) = &released {
            self.close_after_fatal();
            tracing::error!(worker = %self.owner, task_id = %task_id, error = %error,
                "Forge claim shutdown release failed; durable state retained for lease recovery");
        }
        if let (Some(dispatch), Ok(Some(_))) = (&dispatch, &released) {
            self.report_dispatch(dispatch, ForgeCompactionOutcome::NotStarted)
                .await;
        }
        self.record_task_execution_telemetry(
            claim.data_tenant_id,
            task_id,
            Self::metric_strategy(&claim.strategy),
            &tracing::Span::none(),
            started,
            // The committed `retryable` or `cancelled` result; a no-match
            // committed nothing.
            released.as_ref().ok().copied().flatten(),
        )
        .await;
        released.map(|_| ())
    }

    /// Settles one drained attempt, or releases it to durable recovery.
    ///
    /// The reducer runs first, as a predicate: any plan this attempt is known
    /// to have published decides the task immediately and leaves its ambiguous
    /// siblings' Prepared rows to the table-wide reconciliation owner. An
    /// attempt with no known success and at least one unresolved operation
    /// cannot be settled at all — a failure would be a guess and a retry would
    /// republish an effect that may already be live — so it is released
    /// instead, leaving exactly the durable residue a lost process leaves.
    ///
    /// Readiness is retracted the moment an attempt is classified unresolved,
    /// before the release does any local work that can block, so no interval
    /// exists in which this owner advertises ready while knowing its own
    /// publication needs reconciliation.
    ///
    /// # Errors
    ///
    /// Returns the settlement, audit, SQL, or lease-release failure that makes
    /// a further claim by this owner unsafe. Releasing an unresolved attempt is
    /// infallible: it writes nothing durable.
    pub(super) async fn settle_or_release_attempt(
        &self,
        state: ForgeAttemptState,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        if !Self::retains_unknown_acceptance(&state) {
            return self.settle_pooled_attempt(state, shutdown).await;
        }
        tracing::warn!(
            worker = %self.owner,
            task_id = %state.open.claim.task_id,
            unresolved = Self::unknown_operations(&state).len(),
            "Forge task released: an operation's acceptance is unknown and no plan is known to have published"
        );
        // The bit is retracted here rather than at the loop's durable gate,
        // because the release below cancels a heartbeat and awaits a lease
        // release that can block: an owner that already knows its own
        // publication is unreconciled must not stay externally ready for that
        // interval. The durable gate then keeps it false until exact recovery
        // closes or hands on the authority.
        self.publish_readiness(false);
        self.release_unresolved_attempt(state).await;
        Ok(())
    }

    /// Returns whether this drained attempt cannot be settled from what it knows.
    pub(super) fn retains_unknown_acceptance(state: &ForgeAttemptState) -> bool {
        let known_success = state.outcomes.iter().any(|(_, outcome)| {
            matches!(outcome, Ok(result) if !matches!(result, ForgeDispatchResult::AcceptanceUnknown(_)))
        });
        !known_success && !Self::unknown_operations(state).is_empty()
    }

    /// Returns this attempt's unresolved operations, in plan-index order.
    pub(super) fn unknown_operations(state: &ForgeAttemptState) -> Vec<(usize, Uuid)> {
        let mut unresolved: Vec<(usize, Uuid)> = state
            .outcomes
            .iter()
            .filter_map(|(plan_index, outcome)| match outcome {
                Ok(ForgeDispatchResult::AcceptanceUnknown(unknown)) => {
                    Some((*plan_index, unknown.operation_id))
                }
                _ => None,
            })
            .collect();
        unresolved.sort_unstable();
        unresolved
    }

    /// Settles one drained attempt and records the episode it completes.
    ///
    /// # Errors
    ///
    /// Returns the settlement, audit, SQL, or lease-release failure that makes
    /// a further claim by this owner unsafe.
    pub(super) async fn settle_pooled_attempt(
        &self,
        state: ForgeAttemptState,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        #[cfg(feature = "test-support")]
        let (task_id, strategy) = (state.open.claim.task_id, state.open.claim.strategy.clone());
        #[cfg(feature = "test-support")]
        let (tenant, table) = (
            state.open.claim.data_tenant_id,
            state.open.claim.table_ref.table.clone(),
        );
        let result = self.finish_admitted_attempt(state, shutdown).await;
        #[cfg(feature = "test-support")]
        self.observe_settled_claim(task_id, (tenant, &table), &strategy, &result)
            .await;
        result.map(drop)
    }

    /// Publishes one settled episode to the passive test observer.
    ///
    /// Applies the observer's one-shot returned-attempt barrier, then records a
    /// completion only when the episode settled its requested effect; a
    /// superseded envelope, a terminalized payload, and a settled execution
    /// failure are healthy exits that are not completions. The episode's trace
    /// and attempt metric were already recorded when it closed, so production
    /// emits nothing here and the caller still propagates `result` itself.
    #[cfg(feature = "test-support")]
    pub(super) async fn observe_settled_claim(
        &self,
        task_id: Uuid,
        (tenant, table): (DataTenantId, &str),
        strategy: &ForgeClaimStrategy,
        result: &Result<bool, ForgeError>,
    ) {
        self.pause_after_attempt_for_test(tenant, table).await;
        if matches!(result, Ok(true)) {
            self.record_completion(task_id, strategy);
        }
    }

    /// Reconciles one Prepared attempt this owner may claim, if any exists.
    ///
    /// Returns whether an attempt was reconciled, so the caller's slot loop can
    /// retry recovery before taking any ordinary claim. Recovery outranks new
    /// work: a Prepared attempt already produced durable evidence a reader can
    /// observe, so it must be resolved before this owner starts another effect.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the bounded recovery claim fails. A
    /// reconciliation or release failure retains exact evidence and stops the
    /// slot before any later claim. A retained cleanup candidate
    /// ([`ForgeError::CleanupRetained`]) is not a failure: it returns
    /// `Ok(false)` so the caller paces the next same-identity replay.
    ///
    /// # Cancellation
    ///
    /// A cancelled reconciliation leaves the attempt durable for a later owner.
    pub(super) async fn reconcile_one_prepared(
        &self,
        claim_limits: ForgeClaimLimits,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let Some(prepared) = self.claim_prepared(claim_limits).await? else {
            return Ok(false);
        };
        self.reconcile_claimed_prepared(prepared, shutdown).await
    }

    /// Claims one `prepared` attempt for reconciliation by this owner, if any.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the bounded recovery claim fails.
    pub(super) async fn claim_prepared(
        &self,
        claim_limits: ForgeClaimLimits,
    ) -> Result<Option<ForgePreparedTaskClaim>, ForgeError> {
        self.tasks
            .claim_prepared_for_reconciliation(self.owner, claim_limits.lease_seconds)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Reconciles one `prepared` attempt this owner already claimed.
    ///
    /// Returns `true` when the attempt was reconciled, and `false` when an
    /// expired cleanup retained its candidate for replay, so the caller paces
    /// the next replay instead of reclaiming the same refusing candidate.
    ///
    /// # Errors
    ///
    /// A reconciliation or release failure retains exact evidence and is
    /// returned, stopping the slot before any later claim.
    ///
    /// # Cancellation
    ///
    /// A cancelled reconciliation leaves the attempt durable for a later owner.
    pub(super) async fn reconcile_claimed_prepared(
        &self,
        prepared: ForgePreparedTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        #[cfg(feature = "test-support")]
        let (task_id, strategy, tenant, table) = (
            prepared.task.task_id,
            ForgeClaimStrategy::Known(prepared.task.strategy),
            prepared.task.data_tenant_id,
            prepared.task.table_ref.table.clone(),
        );
        let result = self.reconcile_prepared(prepared, shutdown).await;
        #[cfg(feature = "test-support")]
        self.pause_after_attempt_for_test(tenant, &table).await;
        if let Err(error @ ForgeError::CleanupRetained { .. }) = &result {
            // The candidate stays prepared under its exact identity. Reporting
            // no reconciliation lets the slot loop pace its next replay instead
            // of spinning on a root that still refuses the delete.
            tracing::warn!(worker = %self.owner, error = %error, "Prepared Forge cleanup retained its candidate for replay");
            return Ok(false);
        }
        if let Err(error) = result {
            tracing::error!(worker = %self.owner, error = %error, "Prepared Forge task reconciliation stopped; exact evidence retained");
            // A Prepared attempt already produced durable evidence a reader
            // can observe. Continuing past an unresolved one would let this
            // owner start another effect over unreconciled state.
            return Err(error);
        }
        #[cfg(feature = "test-support")]
        self.record_completion(task_id, &strategy);
        Ok(true)
    }

    /// Maps one claimed strategy onto its durable work type, if this build knows it.
    ///
    /// A strategy this build does not know has no `task_type`, so it is
    /// observed by the durable task row and the refusal path, not by a metric.
    pub(super) fn metric_strategy(strategy: &ForgeClaimStrategy) -> Option<ForgeTaskStrategy> {
        match strategy {
            ForgeClaimStrategy::Known(known) => Some(*known),
            ForgeClaimStrategy::Unknown(_) => None,
        }
    }

    /// Publish one observer event after a successful worker execution.
    ///
    /// This is deliberately called after the full durable execution path
    /// returns, so test observation cannot acknowledge or alter a task.
    #[cfg(feature = "test-support")]
    pub(super) fn record_completion(&self, task_id: Uuid, strategy: &ForgeClaimStrategy) {
        if let Some(observer) = &self.completion_observer {
            observer.record_lifecycle(ForgeLifecycleEvent::Terminal {
                task_id,
                worker_id: self.owner,
            });
            observer.record(self.owner, task_id, strategy.clone());
        }
    }

    /// Publish one passive observer event after any supervised attempt returns.
    #[cfg(feature = "test-support")]
    pub(super) fn record_attempt(&self, error: Option<&ForgeError>) {
        if let Some(observer) = &self.completion_observer {
            observer.record_attempt(error);
        }
    }

    /// Publish the passive publication-evidence event for one admitted rewrite.
    /// Apply the observer's one-shot passive returned-attempt barrier to `task_id`.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_attempt_for_test(&self, tenant: DataTenantId, table: &str) {
        if let Some(observer) = &self.completion_observer {
            observer.pause_after_attempt_for_test(tenant, table).await;
        }
    }

    /// Apply the observer's one-shot passive post-reconciliation rewrite barrier.
    ///
    /// Called by a rewrite attempt after its live-operation settlement barrier
    /// passed and before managed planning. Without an armed observer it is a
    /// no-op, so no production decision depends on it.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_rewrite_settlement_for_test(&self) {
        if let Some(observer) = &self.completion_observer {
            observer.pause_after_rewrite_settlement_for_test().await;
        }
    }

    /// Apply the observer's one-shot passive terminal-decision barrier.
    ///
    /// Called only after a dispatch decided its terminal transition and before
    /// the worker reads shutdown, joins the heartbeat, or commits it. Without
    /// an armed observer it is a no-op, so no production decision depends on
    /// it.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_terminal_decision_for_test(&self) {
        if let Some(observer) = &self.completion_observer {
            observer.pause_after_terminal_decision_for_test().await;
        }
    }

    /// Claims and executes at most one task for deterministic integration fixtures.
    ///
    /// Prepared recovery retains priority over ordinary claims exactly as it
    /// does in the supervised worker loop.
    ///
    /// # Errors
    ///
    /// Returns claim, validation, execution, reconciliation, or lifecycle
    /// failures instead of logging them for a later supervised retry.
    #[cfg(feature = "test-support")]
    pub async fn execute_one_for_test(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let limits = self.claim_limits()?;
        self.reclaim_expired_attempts(limits.max_active_per_tenant)
            .await?;
        if let Some(prepared) = self
            .tasks
            .claim_prepared_for_reconciliation(self.owner, limits.lease_seconds)
            .await
            .map_err(ForgeError::Sql)?
        {
            self.reconcile_prepared(prepared, shutdown).await?;
            return Ok(true);
        }
        let claim = self
            .tasks
            .claim_fair(self.owner, limits, None)
            .await
            .map_err(ForgeError::Sql)?;
        let Some(claim) = claim else {
            return Ok(false);
        };
        self.execute_claim(claim, shutdown).await?;
        Ok(true)
    }

    /// Claims one ordinary task with this worker's production owner and limits.
    ///
    /// This narrow seam lets integration tests drive [`Self::execute_claim`]
    /// directly while preserving the same SQL admission transaction used by
    /// the supervised loop.
    ///
    /// # Errors
    ///
    /// Returns configuration, SQL, or persisted-row decoding failures.
    #[cfg(feature = "test-support")]
    pub async fn claim_for_test(&self) -> Result<Option<ForgeTaskClaim>, ForgeError> {
        let limits = self.claim_limits()?;
        self.tasks
            .claim_fair(self.owner, limits, None)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Drives one reserved-slot claim attempt for deterministic fixtures.
    ///
    /// Mirrors [`Self::claim_next`] so an integration test can prove that a
    /// reserved maintenance slot claims a ready maintenance task ahead of a
    /// compaction backlog, then falls back to any strategy when no maintenance
    /// work is ready.
    ///
    /// # Errors
    ///
    /// Returns configuration, SQL, or persisted-row decoding failures.
    #[cfg(feature = "test-support")]
    pub async fn claim_next_for_test(
        &self,
        reserved_maintenance: bool,
    ) -> Result<Option<ForgeTaskClaim>, ForgeError> {
        let limits = self.claim_limits()?;
        self.claim_next(limits, reserved_maintenance)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Executes one already-claimed snapshot-expiry task through the real
    /// fenced path while phase activation is still owned by a later task.
    ///
    /// Everything a production attempt does is reused: the same
    /// [`Self::validate_payload_contract`] gate, the same table binding, the
    /// same claim lease, [`Self::execute_fenced`], and the real
    /// [`Self::finish_claim_execution`] result. Only
    /// [`crate::forge::phase::admits_new_effect`] is bypassed, because snapshot
    /// expiration is not activated for production routing yet and refusing the
    /// claim here would prove nothing about its settlement.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the claim is not an
    /// exact snapshot-expiry task owned by this worker's attempt, when it fails
    /// the production payload contract,
    /// [`ForgeError::FenceLost`] when the claim has lapsed, and every catalog, SQL, object-store, fencing, or audit failure the fenced
    /// execution itself raises.
    #[cfg(feature = "test-support")]
    pub async fn execute_snapshot_expiry_claim_for_test(
        &self,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        self.execute_maintenance_claim_for_test(ForgeTaskStrategy::SnapshotExpiry, claim, shutdown)
            .await
    }

    /// Executes one already-claimed expired-cleanup task through the real
    /// fenced path while phase activation is still owned by a later task.
    ///
    /// # Errors
    ///
    /// Returns the same failures as
    /// [`Self::execute_snapshot_expiry_claim_for_test`].
    #[cfg(feature = "test-support")]
    pub async fn execute_expired_cleanup_claim_for_test(
        &self,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        self.execute_maintenance_claim_for_test(ForgeTaskStrategy::ExpiredCleanup, claim, shutdown)
            .await
    }

    /// Executes one already-claimed orphan-cleanup task through the real
    /// fenced path while phase activation is still owned by a later task.
    ///
    /// # Errors
    ///
    /// Returns the same failures as
    /// [`Self::execute_snapshot_expiry_claim_for_test`].
    #[cfg(feature = "test-support")]
    pub async fn execute_orphan_cleanup_claim_for_test(
        &self,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        self.execute_maintenance_claim_for_test(ForgeTaskStrategy::OrphanCleanup, claim, shutdown)
            .await
    }

    /// Shared body of the phase-bypassing maintenance test entrypoints.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the claim is not an exact task of
    /// `expected` owned by this worker's attempt or fails the production
    /// payload contract, [`ForgeError::FenceLost`] when the claim has lapsed,
    /// and every failure the fenced execution itself raises.
    #[cfg(feature = "test-support")]
    pub(super) async fn execute_maintenance_claim_for_test(
        &self,
        expected: ForgeTaskStrategy,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let started = Instant::now();
        let _active = Self::metric_strategy(&claim.strategy)
            .map(|strategy| self.forge.core.telemetry.active_task(strategy));
        let result = self
            .execute_maintenance_claim_attempt_for_test(expected, &claim, shutdown)
            .await;
        self.record_task_execution_telemetry(
            claim.data_tenant_id,
            claim.task_id,
            Self::metric_strategy(&claim.strategy),
            &tracing::Span::none(),
            started,
            result.as_ref().ok().copied().flatten(),
        )
        .await;
        result.map(|_| ())
    }

    /// Runs the established maintenance adapter under its caller's ownership guard.
    ///
    /// Returns the durable result the attempt's own settlement committed, or
    /// `None` when the frame suspended for pooled admission instead.
    ///
    /// # Errors
    /// Preserves the adapter's validation, fenced execution, and release semantics.
    #[cfg(feature = "test-support")]
    pub(super) async fn execute_maintenance_claim_attempt_for_test(
        &self,
        expected: ForgeTaskStrategy,
        claim: &ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<Option<ForgeTaskResult>, ForgeError> {
        if claim.strategy != ForgeClaimStrategy::Known(expected) {
            return Err(ForgeError::Invariant {
                detail: "the maintenance test entrypoint accepts only its own strategy".to_owned(),
            });
        }
        let attempt = claim.attempt_id.ok_or_else(|| ForgeError::Invariant {
            detail: "claimed Forge task has no attempt generation".to_owned(),
        })?;
        if claim.claimed_by != Some(self.owner) || claim.state != ForgeTaskState::Claimed {
            return Err(ForgeError::Invariant {
                detail: "Forge worker received a claim owned by another attempt".to_owned(),
            });
        }
        Self::validate_payload_contract(claim)?;
        let binding = task_table_binding(
            claim.data_tenant_id,
            claim.execution_tenant_id,
            &claim.table_ref,
        )?;
        let mut lease = self.confirm_claim(claim.task_id, attempt).await?;
        self.open_rewrite_frame(claim, attempt, &binding, &mut lease, shutdown)
            .await
            .map(|frame| match frame {
                OpenedFrame::Complete(settled) => settled.result,
                OpenedFrame::Planned(..) => None,
            })
    }

    /// Invokes the pre-effect shutdown release directly for one planted claim.
    ///
    /// This narrow seam lets an integration test assert the retain-on-advance
    /// property of [`Self::release_cancelled_claim`] without reconstructing the
    /// non-deterministic window between a maintenance `prepared()` commit and
    /// the worker's next cancellation checkpoint. Releasing an already-advanced
    /// claim — in particular a `prepared` row past the pre-effect guard, owned
    /// by this worker and attempt — must be benign: the retry matches no row,
    /// so the method returns `Ok(())` and the durable `prepared` state is
    /// retained for reconciliation rather than surfacing a release error.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] for a genuine database failure and
    /// [`ForgeError::InvalidConfig`] when the release timestamp cannot be read.
    /// A benign no-match against an already-advanced claim is not an error and
    /// returns `Ok(())`.
    #[cfg(feature = "test-support")]
    pub async fn release_cancelled_claim_for_test(
        &self,
        task_id: Uuid,
        attempt: Uuid,
    ) -> Result<(), ForgeError> {
        self.release_cancelled_claim(task_id, attempt)
            .await
            .map(|_| ())
    }

    /// Releases a cooperatively cancelled claim to `retryable` before its
    /// [`ForgeError::Shutdown`] surfaces, draining `forge_active_claims` to zero
    /// at a clean shutdown instead of retaining the claim for lease-expiry
    /// recovery.
    ///
    /// Cooperative cancellation is an event the worker observes with no
    /// pre-effect durable work performed, so releasing the claim is lossless: a
    /// successor reclaims the `retryable` task immediately. This is deliberately
    /// distinct from crash recovery, where cancellation is never observed and
    /// the claim is retained for [`ForgeTasks::reclaim_expired_attempts`] after
    /// its lease TTL.
    ///
    /// The release is guarded to pre-effect ownership. [`ForgeTasks::retry`]
    /// matches only `state IN ('claimed','running')` for this attempt and owner,
    /// so a claim that already advanced past that guard — expiry-reclaimed by
    /// another worker, or transitioned to `prepared` between the caller's
    /// shutdown observation and this call — does not match. That benign no-match
    /// surfaces as [`vala_sql::SqlError::Conflict`] and is treated as
    /// claim-already-advanced: the method returns `Ok(false)` and the caller falls
    /// through to its existing retain-for-recovery path, which is the correct
    /// outcome for a post-effect (`prepared`) claim. This is why a `prepared`
    /// claim under cancellation is observed as clean retention, never a release
    /// error.
    ///
    /// Only the durable claim state changes; the caller still returns
    /// [`ForgeError::Shutdown`], preserving the codebase-wide "shutdown stops
    /// work" signal for both slot exit and in-flight cancellation.
    ///
    /// Returns whether this call committed the release to `retryable`; a
    /// benign no-match committed nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] for a genuine database failure (connection,
    /// pool, or statement error). The release is immediate and Postgres stamps
    /// its own `ready_at`, so no clock read can fail here. A benign no-match is
    /// not an error and returns `Ok(false)`.
    pub(super) async fn release_cancelled_claim(
        &self,
        task_id: Uuid,
        attempt: Uuid,
    ) -> Result<bool, ForgeError> {
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer
            && observer.take_cancelled_claim_release_failure()
        {
            return Err(ForgeError::Sql(vala_sql::SqlError::Conflict {
                detail: "injected Forge cancelled claim release failure".to_owned(),
            }));
        }
        match self.tasks.retry(task_id, attempt, self.owner, None).await {
            // Success releases the claim; a benign `Conflict` means the claim
            // already advanced past the pre-effect guard and stays retained.
            Ok(()) => Ok(true),
            Err(vala_sql::SqlError::Conflict { .. }) => Ok(false),
            Err(error) => Err(ForgeError::Sql(error)),
        }
    }

    /// Applies the supervised slot's single in-execution cooperative-shutdown
    /// settlement to a failed [`Self::execute_claim`] result.
    ///
    /// Executes one planted claim through the production settlement path.
    ///
    /// This narrow seam lets integration tests prove pre-effect retry and
    /// post-effect retention without adding a second settlement after
    /// [`Self::execute_claim`].
    ///
    /// # Errors
    ///
    /// Returns the underlying [`Self::execute_claim`] result unchanged: a
    /// pre-effect cancellation still surfaces [`ForgeError::Shutdown`], and a
    /// post-effect cancellation surfaces [`ForgeError::ShutdownRetained`].
    #[cfg(feature = "test-support")]
    pub async fn execute_and_settle_claim_for_test(
        &self,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        self.execute_claim(claim, shutdown).await.map(|_| ())
    }

    /// Records `task` as an attempt claimed by this worker and executes it.
    ///
    /// Forge work is chosen by the leader or by the coordinator that observed
    /// it, never by a durable queue; the row exists only as the attempt's
    /// evidence, so start, settlement and recovery stay those of
    /// [`Self::execute_claim`]. Returns `Ok(false)` without effect when the
    /// table already has an active attempt or the exact plan was recorded.
    /// A cancelled `shutdown` — coordinator shutdown or the revocation of
    /// the leader term that chose the work — records nothing, so no new
    /// attempt starts once that authority has ended.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when `shutdown` is already cancelled,
    /// validation and SQL errors from recording the attempt, and the errors
    /// of [`Self::execute_claim`].
    pub async fn execute_accepted(
        &self,
        task_id: Uuid,
        task: &NewForgeTask,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        if shutdown.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        let Some(claim) = self
            .tasks
            .insert_claimed(
                task_id,
                task,
                self.owner,
                self.claim_limits()?.lease_seconds,
            )
            .await
            .map_err(ForgeError::Sql)?
        else {
            return Ok(false);
        };
        crate::forge::metrics::ForgeTelemetry::record_task_created(task.strategy);
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.record_lifecycle(ForgeLifecycleEvent::Planned {
                task_id,
                tenant: task.data_tenant_id,
                table: task.table_ref.table.clone(),
                inputs: task.plan.inputs.clone(),
            });
        }
        let result = self.execute_claim(claim, shutdown).await;
        // Observed exactly like a claimed attempt, so a scenario waits on one
        // seam whichever route ran the task.
        #[cfg(feature = "test-support")]
        self.observe_settled_claim(
            task_id,
            (task.data_tenant_id, &task.table_ref.table),
            &ForgeClaimStrategy::Known(task.strategy),
            &result,
        )
        .await;
        result
    }

    /// Promotes what one table owes through this executor, as the coordinator does.
    ///
    /// # Errors
    ///
    /// Returns every failure the coordinator's promotion route returns.
    #[cfg(feature = "test-support")]
    pub async fn promote_for_test(
        &self,
        tenant: DataTenantId,
        table_ref: &ForgeTaskTableIdentity,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        self.forge
            .promote_table(self, tenant, table_ref, shutdown)
            .await
    }

    /// Executes one exact claimed task through validation, table fencing,
    /// bounded rewrite, exact evidence persistence, and terminal audit.
    ///
    /// Reserved, maintenance, and malformed payloads terminalize before catalog
    /// load or object IO. Supported tasks confirm their claim, the table's only
    /// exclusive authority, before any catalog or object-store effect.
    ///
    /// Returns whether the requested strategy effect settled successfully. A
    /// superseded legacy envelope, a terminalized malformed payload, a
    /// superseded base snapshot, and an execution failure this attempt durably
    /// settled all return `Ok(false)`: nothing a reader can observe was
    /// produced, but this owner may take another claim. The durable task row
    /// remains the authority for what happened; the boolean is private control
    /// flow, not a second state taxonomy.
    ///
    /// # Errors
    ///
    /// Returns only failures that make a further claim by this owner unsafe:
    /// durable settlement, audit, SQL, claim, and reconciliation failures. An
    /// execution failure whose settlement commits is reported as `Ok(false)`
    /// instead, and its error is still observed once by the attempt seam.
    pub async fn execute_claim(
        &self,
        claim: ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let started = Instant::now();
        let active = Self::metric_strategy(&claim.strategy)
            .map(|strategy| self.forge.core.telemetry.active_task(strategy));
        let open = Self::open_claim_episode(claim, started, active);
        // One claim of its own still runs through the pool, because the pool is
        // the only implementation of plan admission and drain. A single-attempt
        // pool simply never has a sibling to interleave with.
        let mut pool = ForgeAttemptPool::new(&self.config);
        match self.begin_claim_episode(open, shutdown, &mut pool).await {
            ClaimStep::Closed(result) => result,
            ClaimStep::Admitted => self.drain_pool(&mut pool, shutdown).await,
        }
    }

    /// Drains every attempt suspended in one pool, reporting the last result.
    ///
    /// Used by the single-claim entry points, whose pool holds exactly one
    /// attempt; the event loop drains incrementally instead so it can keep
    /// claiming while plans run.
    ///
    /// # Errors
    ///
    /// Returns the first settlement failure that makes further work unsafe.
    pub(super) async fn drain_pool(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let mut settled = false;
        loop {
            for state in self.start_fitting_plans(pool, shutdown) {
                settled = self.finish_admitted_attempt(state, shutdown).await?;
            }
            if !pool.has_plans_in_flight() {
                return Ok(settled);
            }
            let Some(completion) = pool.completion_rx.recv().await else {
                return Ok(settled);
            };
            if let Some(state) = Self::record_plan_completion(pool, completion)? {
                settled = self.finish_admitted_attempt(state, shutdown).await?;
            }
        }
    }

    /// Opens one ownership episode's observation frame.
    ///
    /// The claim-time instant and the active-task gauge are taken before any
    /// validation, so an episode that suspends on the worker-wide plan queue
    /// measures and reports exactly what an inline one does.
    pub(super) fn open_claim_episode(
        claim: ForgeTaskClaim,
        started: Instant,
        active: Option<ForgeActiveTask>,
    ) -> OpenClaim {
        let span = tracing::info_span!(
            "bifrost.forge.task.execute",
            strategy = claim.strategy.as_str(),
            result = tracing::field::Empty,
            role = "forge_worker",
            task_id = %claim.task_id,
            attempt_id = tracing::field::Empty,
        );
        if let Some(attempt) = claim.attempt_id {
            span.record("attempt_id", tracing::field::display(attempt));
        }
        OpenClaim {
            claim,
            started,
            active,
            span,
        }
    }

    /// Starts one claimed episode, suspending it when it plans compaction work.
    ///
    /// Returns [`ClaimStep::Admitted`] once the attempt's plans are in the
    /// worker pool; the episode is then settled by
    /// [`Self::finish_admitted_attempt`] when its last plan drains. Every other
    /// strategy and every short-circuit settles and observes itself here, so
    /// both paths reach exactly one [`Self::close_claim_episode`].
    pub(super) async fn begin_claim_episode(
        &self,
        open: OpenClaim,
        shutdown: &CancellationToken,
        pool: &mut ForgeAttemptPool,
    ) -> ClaimStep {
        let started = tracing::Instrument::instrument(
            self.begin_claim_attempt(&open.claim, shutdown),
            open.span.clone(),
        )
        .await;
        match started {
            Ok(AttemptStart::Planned(admitted)) => {
                let AdmittedRewrite {
                    attempt,
                    binding,
                    stage,
                    lease,
                    fenced,
                    shared,
                    plans,
                } = *admitted;
                let refused = pool.admit(
                    self,
                    ForgeAttemptState {
                        open,
                        attempt,
                        binding,
                        stage,
                        lease,
                        fenced,
                        shared,
                        refusals: Vec::new(),
                        outcomes: Vec::new(),
                        queued: 0,
                        running: 0,
                    },
                    plans,
                );
                match refused {
                    Some(state) => {
                        ClaimStep::Closed(self.finish_admitted_attempt(state, shutdown).await)
                    }
                    None => ClaimStep::Admitted,
                }
            }
            Ok(AttemptStart::Settled(settled)) => {
                ClaimStep::Closed(self.close_claim_episode(open, Ok(settled)).await)
            }
            Err(error) => ClaimStep::Closed(self.close_claim_episode(open, Err(error)).await),
        }
    }

    /// Observes one finished episode exactly once and releases its frame.
    ///
    /// Both the inline and the pooled path end here, so an attempt is observed
    /// once no matter which one settled it. The result is recorded before the
    /// active-task gauge is released, so a reader never sees a task counted as
    /// active after its result was recorded.
    ///
    /// `outcome` is either the slot-fatal failure or the durably settled
    /// attempt. A settled attempt is observed under the result its own
    /// settlement committed; only a slot-fatal failure, whose last commit may
    /// or may not have landed, is observed from the durable row. Exactly one
    /// passive observation is made per attempt:
    /// a settled execution failure is observed even though the episode closes
    /// with a healthy `false`, so the failure stays observable without turning
    /// a settled outcome into a slot-fatal error.
    ///
    /// # Errors
    ///
    /// Returns `outcome`'s slot-fatal failure unchanged; observation is
    /// diagnostic-only.
    pub(super) async fn close_claim_episode(
        &self,
        open: OpenClaim,
        outcome: Result<ForgeSettledAttempt, ForgeError>,
    ) -> Result<bool, ForgeError> {
        let OpenClaim {
            claim,
            started,
            active,
            span,
        } = open;
        if outcome.is_err() {
            self.close_after_fatal();
        }
        let dispatch = self
            .dispatched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&claim.task_id);
        if let Some(dispatch) = dispatch {
            let reported = match &outcome {
                Ok(settled) if settled.result == Some(ForgeTaskResult::Succeeded) => {
                    ForgeCompactionOutcome::Succeeded
                }
                _ => ForgeCompactionOutcome::Failed,
            };
            self.report_dispatch(&dispatch, reported).await;
        }
        #[cfg(feature = "test-support")]
        if outcome.is_err()
            && let Some(observer) = &self.completion_observer
        {
            observer.pause_fatal_observation_for_test().await;
        }
        self.record_task_execution_telemetry(
            claim.data_tenant_id,
            claim.task_id,
            Self::metric_strategy(&claim.strategy),
            &span,
            started,
            outcome.as_ref().ok().and_then(|settled| settled.result),
        )
        .await;
        drop(span);
        #[cfg(feature = "test-support")]
        self.record_attempt(match &outcome {
            Ok(settled) => settled.failure.as_ref(),
            Err(error) => Some(error),
        });
        drop(active);
        outcome.map(|settled| settled.effect)
    }

    /// Runs one claimed attempt, returning its durably settled execution result.
    ///
    /// A settled execution failure is returned inside
    /// [`AttemptStart::Settled`] rather than as this method's error, because
    /// durable settlement makes it a healthy worker outcome.
    ///
    /// # Errors
    ///
    /// Returns every failure [`Self::execute_claim`] documents.
    pub(super) async fn begin_claim_attempt(
        &self,
        claim: &ForgeTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<AttemptStart, ForgeError> {
        let task = claim;
        if claim.execution_tenant_id != task.data_tenant_id {
            return Err(ForgeError::Invariant {
                detail: "Forge task tenant differs from claim execution context".to_owned(),
            });
        }
        let attempt = task.attempt_id.ok_or_else(|| ForgeError::Invariant {
            detail: "claimed Forge task has no attempt generation".to_owned(),
        })?;
        if task.claimed_by != Some(self.owner) || task.state != ForgeTaskState::Claimed {
            return Err(ForgeError::Invariant {
                detail: "Forge worker received a claim owned by another attempt".to_owned(),
            });
        }
        let binding = task_table_binding(
            task.data_tenant_id,
            claim.execution_tenant_id,
            &task.table_ref,
        )?;
        let stage = match Self::validate_payload(task) {
            Ok(validated) => validated,
            Err(error) => {
                let result = self
                    .fail_before_effect(task, attempt, error.to_string())
                    .await?;
                // Terminalizing a malformed payload is a healthy worker outcome
                // that produced no effect.
                return Ok(AttemptStart::Settled(ForgeSettledAttempt::committed(
                    false, result,
                )));
            }
        };
        // An orphan-cleanup prefix is a delete authority, and a well-shaped one
        // belonging to a sibling table would still be a cross-table delete. The
        // dispatch's catalog-derived comparison catches metadata drift but only
        // after a lease and a catalog load; the binding already names this
        // task's own table, so the mismatch is refused here, before any lease,
        // catalog, listing, stat, or delete happens at all.
        if matches!(stage, ForgeExecutionStage::OrphanGc) {
            let prefix = claim
                .plan
                .orphan_cleanup_prefix(true)
                .map_err(ForgeError::Sql)?;
            let owned_forge = crate::forge::orphan_gc::forge_data_prefix(&binding);
            let owned_bulk = crate::forge::orphan_gc::bulk_data_prefix(&binding);
            if prefix != owned_forge && prefix != owned_bulk {
                return Err(ForgeError::Invariant {
                    detail: format!(
                        "orphan cleanup plan prefix {prefix} is not an enabled table orphan root ({owned_forge} or {owned_bulk})"
                    ),
                });
            }
        }
        let mut lease = self.confirm_claim(task.task_id, attempt).await?;
        let opened = self
            .open_rewrite_frame(task, attempt, &binding, &mut lease, shutdown)
            .await;
        let result = match opened {
            Ok(OpenedFrame::Planned(shared, plans, fenced)) => {
                return Ok(AttemptStart::Planned(Box::new(AdmittedRewrite {
                    attempt,
                    binding,
                    stage,
                    lease,
                    fenced,
                    shared,
                    plans,
                })));
            }
            Ok(OpenedFrame::Complete(settled)) => Ok(settled),
            Err(error) => Err(error),
        };
        self.settle_claim_execution(ClaimExecutionOutcome {
            task,
            attempt,
            stage,
            result,
        })
        .await
        .map(AttemptStart::Settled)
    }
}
