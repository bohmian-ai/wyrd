#[cfg(feature = "test-support")]
use super::ForgeLifecycleEvent;
use super::{
    BifrostTableMaintenanceAuthority, CancellationToken, ClaimExecutionOutcome, CleanupAttempt,
    CutTableRef, DataTenantId, ExpiryTaskAuthority, ExpiryTerminal, FORGE_TASK_PAYLOAD_VERSION,
    FencedAttempt, FencedStart, ForgeAttemptPool, ForgeAttemptState, ForgeClaimStrategy,
    ForgeCommittedPublication, ForgeCommittedVolume, ForgeCompactionPlanRunner,
    ForgeCompactionType, ForgeDispatchRequest, ForgeDispatchResult, ForgeError,
    ForgeExecutionEvidenceState, ForgeExecutionStage, ForgeExpirationAuthority, ForgeFailureClass,
    ForgeLease, ForgePlanCompletion, ForgePreparedTaskClaim, ForgePromotionSettlement,
    ForgeRewriteAttempt, ForgeScribePromotionPhase, ForgeSettledAttempt, ForgeSnapshotExpiryIntent,
    ForgeSnapshotExpiryResult, ForgeTask, ForgeTaskClaim, ForgeTaskEvidence, ForgeTaskResult,
    ForgeTaskState, ForgeTaskStrategy, ForgeTaskTransition, ForgeTelemetry, ForgeTerminal,
    ForgeWorker, FromStr, Instant, LIVE_REWRITE_PARAMETER_KIND, OpenedFrame, PromotionPlanStatus,
    RewriteAdmission, SnapshotWatermark, Table, TaskProgressEffect, TenantTableBinding, Value,
    durable_task_result, prepared_effect_progressed, reconciliation_is_fatal, task_progress_effect,
    task_table_binding,
};
use crate::forge::{Arc, Uuid};

impl ForgeWorker {
    /// Settles one attempt's execution failure before outer observation.
    ///
    /// Returns the attempt once it is durably settled: the committed outcome
    /// the execution produced, or the execution failure whose durable
    /// settlement committed — a healthy outcome rather than a reason to stop
    /// claiming — together with the result that failure settlement committed.
    /// The settling transition is also the table's release, because the
    /// active task row is the table's only exclusive authority.
    ///
    /// # Errors
    ///
    /// Returns the settlement failure when the durable row could not be made to
    /// describe this attempt. That leaves this owner unable to prove what it
    /// did, so it must stop claiming.
    pub(super) async fn settle_claim_execution(
        &self,
        outcome: ClaimExecutionOutcome<'_>,
    ) -> Result<ForgeSettledAttempt, ForgeError> {
        let ClaimExecutionOutcome {
            task,
            attempt,
            stage,
            result,
        } = outcome;
        if let Err(error) = &result {
            tracing::warn!(
                task_id = %task.task_id,
                attempt_id = %attempt,
                failure_class = error.failure_class().as_str(),
                error = %error,
                "Forge task execution failed"
            );
        }
        let failed = result.is_err();
        // An execution failure is only a healthy worker outcome once its
        // durable settlement commits. A settlement failure means the durable
        // row no longer describes what this owner did, so it is preserved and
        // propagated after the remaining bookkeeping rather than logged away.
        let settled = match result {
            Ok(settled) => Ok(settled),
            Err(error) => self.settle_failed_execution(task, attempt, error).await,
        };
        tracing::debug!(
            task_id = %task.task_id,
            stage = ?stage,
            failed,
            "Forge task execution stage returned"
        );
        settled
    }

    /// Durably settles one execution failure as an observed attempt outcome.
    ///
    /// Once the failure commits to durable state the caller reports it as an
    /// observed attempt failure rather than as a reason to stop claiming,
    /// under the result its settlement committed.
    ///
    /// # Errors
    ///
    /// Returns the settlement failure, after closing this owner's slot, when
    /// the durable row could not be made to describe the failed attempt; the
    /// claim is retained for expiry recovery.
    pub(super) async fn settle_failed_execution(
        &self,
        task: &ForgeTaskClaim,
        attempt: Uuid,
        error: ForgeError,
    ) -> Result<ForgeSettledAttempt, ForgeError> {
        match self.settle_execution_failure(task, attempt, &error).await {
            Ok(result) => Ok(ForgeSettledAttempt {
                effect: false,
                result,
                #[cfg(feature = "test-support")]
                failure: Some(error),
            }),
            Err(settlement) => {
                tracing::error!(task_id=%task.task_id, error=%settlement, "Forge failure settlement failed; claim retained for expiry recovery");
                self.close_after_fatal();
                Err(settlement)
            }
        }
    }

    /// Records one completed ownership episode's durable result.
    ///
    /// The worker never infers the result from the Rust return value:
    /// successful execution can durably cancel a superseded task, and an error
    /// can leave the task retryable. `committed` is the result the settling
    /// transaction itself committed, so a settled episode records it without
    /// another read. Only when this owner cannot name what committed — a
    /// slot-fatal failure whose last commit may or may not have landed, a
    /// benign no-match release, or a post-effect retention — is the durable
    /// `(state, failure_class)` pair read instead; a nonterminal or unread
    /// state emits nothing.
    pub(super) async fn record_task_execution_telemetry(
        &self,
        tenant: DataTenantId,
        task_id: Uuid,
        strategy: Option<ForgeTaskStrategy>,
        span: &tracing::Span,
        started: Instant,
        committed: Option<ForgeTaskResult>,
    ) {
        let result = if let Some(result) = committed {
            result
        } else {
            let Ok(Some(observation)) = self.durable_task_observation(tenant, task_id).await else {
                return;
            };
            let Some(result) = durable_task_result(observation) else {
                return;
            };
            result
        };
        span.record("result", result.as_str());
        let Some(task_type) = strategy else {
            return;
        };
        ForgeTelemetry::record_task_attempt(task_type, result, started.elapsed());
    }

    /// Reads the authoritative post-attempt state and durable failure class.
    ///
    /// Used only for an episode whose own settlement cannot name what it
    /// committed; a settled episode carries its committed result instead.
    ///
    /// # Errors
    ///
    /// Returns tenant-connection, SQL, or durable-state parsing errors. The
    /// caller treats an observation failure as diagnostic-only because the
    /// underlying task transition has already committed independently.
    pub(super) async fn durable_task_observation(
        &self,
        tenant: DataTenantId,
        task_id: Uuid,
    ) -> Result<Option<(ForgeTaskState, Option<ForgeFailureClass>)>, ForgeError> {
        let mut conn = self
            .forge
            .core
            .vala
            .tenant_conn(tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT state, failure_class FROM vala.forge_tasks WHERE task_id = $1 AND data_tenant_id = $2",
        )
        .bind(task_id)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(vala_sql::SqlError::from)
        .map_err(ForgeError::Sql)?;
        let Some((state, failure_class)) = row else {
            return Ok(None);
        };
        let state = ForgeTaskState::from_str(&state).map_err(ForgeError::Sql)?;
        let failure_class = failure_class
            .map(|class| ForgeFailureClass::from_sql(&class))
            .transpose()
            .map_err(ForgeError::Sql)?;
        Ok(Some((state, failure_class)))
    }

    /// Reconciles one taken-over Prepared attempt from its exact stored evidence.
    ///
    /// Recovery never repeats the rewrite or reconstructs a serialized table.
    /// It verifies the committed snapshot remains retained and hashes the exact
    /// metadata object named by durable evidence before terminalizing.
    ///
    /// # Errors
    ///
    /// Returns malformed identity/evidence, lease, catalog, object-read,
    /// heartbeat, digest mismatch, audit, or fencing failures. Any failure
    /// retains the Prepared row for another bounded takeover.
    /// Validates one Prepared claim's tenancy, attempt, and ownership, and
    /// resolves the table binding reconciliation acts on.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the claim's execution tenant
    /// differs from the task's data tenant, the task carries no attempt
    /// generation, or the task is no longer Prepared under this owner.
    pub(super) fn prepared_claim_context(
        &self,
        claim: &ForgePreparedTaskClaim,
    ) -> Result<(Uuid, TenantTableBinding), ForgeError> {
        let task = &claim.task;
        if claim.execution_tenant_id != task.data_tenant_id {
            return Err(ForgeError::Invariant {
                detail: "Prepared task tenant differs from claim execution context".to_owned(),
            });
        }
        let attempt = task.attempt_id.ok_or_else(|| ForgeError::Invariant {
            detail: "Prepared Forge task has no attempt generation".to_owned(),
        })?;
        if task.state != ForgeTaskState::Prepared || task.claimed_by != Some(self.owner) {
            return Err(ForgeError::Invariant {
                detail: "Prepared Forge reconciliation ownership changed".to_owned(),
            });
        }
        let binding = task_table_binding(
            task.data_tenant_id,
            claim.execution_tenant_id,
            &task.table_ref,
        )?;
        Ok((attempt, binding))
    }

    /// Observes one Prepared ownership episode from claim through reconciliation.
    ///
    /// The ordinary active guard is shared with recovery; no synthetic ordinary
    /// claim is needed. The guard drops before the caller's post-attempt barrier.
    ///
    /// # Errors
    /// Returns the original reconciliation/release error; telemetry never replaces it.
    /// Every error closes the worker's run controls except
    /// [`ForgeError::CleanupRetained`], which leaves the prepared candidate for
    /// a later same-identity replay.
    ///
    /// # Cancellation
    /// Retains exact Prepared evidence when recovery cannot finish under shutdown.
    pub(super) async fn reconcile_prepared(
        &self,
        claim: ForgePreparedTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let started = Instant::now();
        let _active = self.forge.core.telemetry.active_task(claim.task.strategy);
        let span = tracing::info_span!("bifrost.forge.task.execute",
            strategy = claim.task.strategy.as_str(), result = tracing::field::Empty,
            role = "forge_worker", task_id = %claim.task.task_id, attempt_id = tracing::field::Empty);
        if let Some(attempt) = claim.task.attempt_id {
            span.record("attempt_id", tracing::field::display(attempt));
        }
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer {
            observer.record_lifecycle(ForgeLifecycleEvent::Claimed {
                task_id: claim.task.task_id,
                worker_id: self.owner,
            });
            observer.pause_after_claim_for_test().await;
        }
        let result = tracing::Instrument::instrument(
            self.reconcile_prepared_attempt(&claim, shutdown),
            span.clone(),
        )
        .await;
        let fatal = reconciliation_is_fatal(&result);
        if fatal {
            self.close_after_fatal();
        }
        #[cfg(feature = "test-support")]
        if fatal && let Some(observer) = &self.completion_observer {
            observer.pause_fatal_observation_for_test().await;
        }
        self.record_task_execution_telemetry(
            claim.task.data_tenant_id,
            claim.task.task_id,
            Some(claim.task.strategy),
            &span,
            started,
            // Every successful reconciliation commits `Prepared` to `Succeeded`;
            // a failure retains `Prepared`, which the durable row then reports.
            result.is_ok().then_some(ForgeTaskResult::Succeeded),
        )
        .await;
        drop(span);
        #[cfg(feature = "test-support")]
        self.record_attempt(result.as_ref().err());
        result
    }

    /// Confirms this worker's claim on one task as the attempt's table lease.
    ///
    /// The claim was granted when the task row became this table's one active
    /// task, so no second acquisition exists that another owner could win.
    /// Confirmation renews the claim once and starts its local renewal clock.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when the claim lapsed or passed to
    /// another attempt, and the renewal's configuration and SQL failures.
    pub(super) async fn confirm_claim(
        &self,
        task_id: Uuid,
        attempt: Uuid,
    ) -> Result<ForgeLease, ForgeError> {
        ForgeLease::confirm(
            self.tasks.clone(),
            task_id,
            attempt,
            self.owner,
            self.forge.core.config.lease_ttl,
        )
        .await
    }

    /// Validates and reconciles a borrowed Prepared claim while its caller owns telemetry.
    ///
    /// # Errors
    /// Returns identity, evidence, heartbeat, and settlement failures. A
    /// retained cleanup candidate surfaces as [`ForgeError::CleanupRetained`]
    /// without closing the worker's run controls.
    ///
    /// # Cancellation
    /// Cancellation retains durable evidence for a later fenced owner.
    pub(super) async fn reconcile_prepared_attempt(
        &self,
        claim: &ForgePreparedTaskClaim,
        shutdown: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let (attempt, binding) = self.prepared_claim_context(claim)?;
        let task = &claim.task;
        let evidence = task
            .evidence
            .as_ref()
            .and_then(vala_sql::row_types::forge_tasks::ForgeTaskRowEvidence::publication)
            .ok_or_else(|| ForgeError::Reconciliation {
                detail: "Prepared Forge task has no committed evidence".to_owned(),
            })?;
        let mut lease = self.confirm_claim(task.task_id, attempt).await?;
        // Prepared-effect recovery runs post-commit idempotent cleanup behind a
        // durable cursor; graceful shutdown cooperatively drains it, so both
        // heartbeat tokens are the same shutdown-sensitive `operation_stop`
        // (this path has no shutdown-decoupled in-flight commit to protect).
        let operation_stop = shutdown.child_token();
        let heartbeat = self.spawn_authority_heartbeat(
            lease.clone(),
            operation_stop.clone(),
            operation_stop.clone(),
        );
        let progressed = prepared_effect_progressed(evidence, task.base_snapshot_id);
        let reconciliation = self
            .resume_prepared_effect(
                task,
                attempt,
                &binding,
                &mut lease,
                evidence,
                &operation_stop,
            )
            .await;
        if reconciliation_is_fatal(&reconciliation) {
            self.close_after_fatal();
        }
        operation_stop.cancel();
        let heartbeat_result = heartbeat
            .await
            .map_err(|error| ForgeError::Invariant {
                detail: format!("Forge reconciliation heartbeat panicked: {error}"),
            })
            .and_then(std::convert::identity);
        if heartbeat_result.is_err() {
            self.close_after_fatal();
        }
        let result = async {
            heartbeat_result?;
            let terminal = reconciliation?;
            lease.require_fence().await?;
            if let Some(terminal) = terminal {
                return self.forge.commit_expiry_terminal(terminal).await;
            }
            self.persist_terminal_success(
                ForgeTaskTransition {
                    task_id: task.task_id,
                    attempt_id: attempt,
                    owner: self.owner,
                    expected: ForgeTaskState::Prepared,
                    next: ForgeTaskState::Succeeded,
                },
                task.data_tenant_id,
                &task.table_ref,
                &lease,
                task_progress_effect(
                    &ForgeClaimStrategy::Known(task.strategy),
                    task.base_snapshot_id,
                    &task.plan.parameters,
                    progressed,
                ),
            )
            .await
        }
        .await;
        if reconciliation_is_fatal(&result) {
            self.close_after_fatal();
        }
        result
    }

    /// Verifies and resumes every external effect owned by one Prepared task.
    ///
    /// Returns the terminal transition a resumed snapshot expiration decided.
    /// Takeover preserves `attempt_id`, replaces the current owner and renews
    /// the claim, and the expiration then decides to settle or release the
    /// operation its own claim rows name; the caller commits that decision
    /// after the heartbeat stops. Every other strategy returns `None` and
    /// leaves the ordinary Prepared success to the caller.
    ///
    /// # Errors
    ///
    /// Returns evidence, cleanup, orphan, fencing, catalog, or cancellation
    /// failures, and [`ForgeError::Reconciliation`] when a prepared expiration
    /// still cannot be settled.
    pub(super) async fn resume_prepared_effect(
        &self,
        task: &ForgeTask,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        evidence: &ForgeTaskEvidence,
        stop: &CancellationToken,
    ) -> Result<Option<ExpiryTerminal>, ForgeError> {
        lease.require_fence().await?;
        if task.strategy == ForgeTaskStrategy::SnapshotExpiry {
            let key = crate::forge::compact::ForgeTableKey {
                tenant: task.data_tenant_id,
                table_ref: binding.table_ref.clone(),
            };
            return self
                .forge
                .run_snapshot_expiry_for_table(
                    lease,
                    &key,
                    binding,
                    &ExpiryTaskAuthority {
                        task: task.task_id,
                        attempt,
                        worker: self.owner,
                    },
                    self.forge.core.clock.now()?,
                    stop,
                )
                .await?
                .terminal
                .map(Some)
                .ok_or_else(|| ForgeError::Reconciliation {
                    detail: "prepared snapshot expiration could not be settled or released"
                        .to_owned(),
                });
        }
        let table = self.forge.load_table(&binding.table_ident()).await?;
        self.verify_committed_evidence(binding, &table, evidence)
            .await?;
        if task.strategy == ForgeTaskStrategy::ExpiredCleanup {
            self.resume_expired_cleanup(
                CleanupAttempt {
                    task_id: task.task_id,
                    tenant: task.data_tenant_id,
                    attempt,
                    binding,
                },
                lease,
                &task.plan,
                &table,
                evidence,
                stop,
            )
            .await?;
        }
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        Ok(None)
    }

    /// Validates the closed strategy and payload contract without IO.
    ///
    /// This is the phase-independent half of the worker's pre-effect gate: the
    /// exact input set, the closed strategy, and that strategy's own parameter
    /// contract. Each retained strategy keeps its contract here even while the
    /// activation boundary refuses it, because a strategy whose contract stops
    /// being checked is a strategy whose contract has quietly rotted by the
    /// time its own activation task arrives. It is separate from
    /// [`Self::validate_payload`] so the snapshot-expiry test entrypoint, which
    /// exists only because that one strategy is not phase-activated yet, still
    /// enforces every contract production enforces.
    ///
    /// # Errors
    ///
    /// Returns an invariant error for an unknown or reserved strategy,
    /// malformed parameters, or an empty exact input set, and the SQL refusal
    /// of a cleanup plan whose candidates do not all belong to the task table.
    pub(super) fn validate_payload_contract(
        task: &ForgeTaskClaim,
    ) -> Result<ForgeExecutionStage, ForgeError> {
        // Expired cleanup is the one strategy whose exact work is its
        // parameters rather than its inputs: it deletes objects no snapshot
        // reaches, so an input file set would be meaningless and an empty one
        // is the contract.
        let cleanup = matches!(
            task.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ExpiredCleanup)
        );
        if task.plan.inputs.is_empty() != cleanup {
            return Err(ForgeError::Invariant {
                detail: if cleanup {
                    "Forge expired cleanup carries inputs its payload contract forbids".to_owned()
                } else {
                    "Forge task payload carries no exact inputs".to_owned()
                },
            });
        }
        if cleanup {
            // The copied plan is authoritative for what this task deletes, so
            // the consumer re-binds it to the table the task row is filed under
            // before any lease, catalog, stat, or delete can happen.
            task.plan
                .expired_cleanup_payload(ForgeTaskStrategy::ExpiredCleanup, true)
                .and_then(|payload| payload.validate_for_table(&task.table_ref))
                .map_err(ForgeError::Sql)?;
            return Ok(ForgeExecutionStage::ExpiredCleanup);
        }
        if matches!(
            task.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::OrphanCleanup)
        ) {
            // Orphan cleanup's single input is a scan prefix, not a file set,
            // and its parameters carry the immutable cutoff. Both shapes are
            // re-validated here; the prefix is bound to this task's own table
            // in the dispatch, where the catalog location is available.
            task.plan
                .orphan_cleanup_payload(ForgeTaskStrategy::OrphanCleanup, true)
                .map_err(ForgeError::Sql)?;
            task.plan
                .orphan_cleanup_prefix(true)
                .map_err(ForgeError::Sql)?;
            return Ok(ForgeExecutionStage::OrphanGc);
        }
        let (expected_kind, stage) = match &task.strategy {
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion) => (
                crate::forge::scribe_promotion::SCRIBE_PROMOTION_PARAMETER_KIND,
                ForgeExecutionStage::ScribePromotion,
            ),
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles) => (
                LIVE_REWRITE_PARAMETER_KIND,
                ForgeExecutionStage::IcebergRewrite,
            ),
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry) => {
                ("maintenance", ForgeExecutionStage::SnapshotExpiry)
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ManifestRewrite) => (
                crate::forge::gc::MANIFEST_REWRITE_PARAMETER_KIND,
                ForgeExecutionStage::ManifestRewrite,
            ),
            ForgeClaimStrategy::Known(ForgeTaskStrategy::PartitionExpiry) => (
                crate::forge::expiration::PARTITION_EXPIRY_PARAMETER_KIND,
                ForgeExecutionStage::PartitionExpiry,
            ),
            ForgeClaimStrategy::Known(
                ForgeTaskStrategy::ExpiredCleanup | ForgeTaskStrategy::OrphanCleanup,
            )
            | ForgeClaimStrategy::Unknown(_) => {
                return Err(ForgeError::Invariant {
                    detail: format!("unsupported Forge task strategy {}", task.strategy.as_str()),
                });
            }
        };
        let parameters = task
            .plan
            .parameters
            .as_object()
            .ok_or_else(|| ForgeError::Invariant {
                detail: "Forge task parameters must be an object".to_owned(),
            })?;
        if !Self::parameters_match_strategy(&task.strategy, expected_kind, parameters) {
            return Err(ForgeError::Invariant {
                detail: "Forge task parameters do not match the strategy contract".to_owned(),
            });
        }
        Ok(stage)
    }

    /// Validates strategy-specific parameter fields for one claimed task.
    pub(super) fn parameters_match_strategy(
        strategy: &ForgeClaimStrategy,
        expected_kind: &str,
        parameters: &serde_json::Map<String, Value>,
    ) -> bool {
        match strategy {
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion) => {
                crate::forge::scribe_promotion::ScribePromotionPlan::from_parameters(parameters)
                    .is_ok()
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry) => {
                ForgeSnapshotExpiryIntent::parse(strategy, parameters).is_some()
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles) => {
                let compaction_type = parameters.get("compaction_type").map(|raw| {
                    raw.as_str()
                        .is_some_and(|raw| ForgeCompactionType::parse(raw).is_ok())
                });
                let dispatch = parameters
                    .get("dispatch")
                    .map(|raw| raw.as_str().is_some_and(|raw| Uuid::parse_str(raw).is_ok()));
                parameters.get("kind").and_then(Value::as_str) == Some(expected_kind)
                    && compaction_type.unwrap_or(true)
                    && dispatch.unwrap_or(true)
                    && parameters.len()
                        == 1 + usize::from(compaction_type.is_some())
                            + usize::from(dispatch.is_some())
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::PartitionExpiry) => {
                parameters.get("kind").and_then(Value::as_str) == Some(expected_kind)
                    && Self::partition_expiry_cutoff(parameters).is_some()
                    && parameters.len() == 2
            }
            _ => {
                parameters.get("kind").and_then(Value::as_str) == Some(expected_kind)
                    && parameters.len() == 1
            }
        }
    }

    /// Validates the payload contract and then this phase's activation.
    ///
    /// This is the worker's pre-effect gate. It runs before the publication
    /// lease, the table load, and every dispatch arm, so a claim it refuses has
    /// touched no catalog, no object store, and no durable transition.
    ///
    /// The phase boundary is the last check rather than the first: a claim is
    /// refused for being malformed before it is refused for being early, so
    /// widening the phase later cannot turn a contract violation into a
    /// silently accepted task. A claim that reached durable state without
    /// passing the scheduler's admission gate therefore still cannot produce a
    /// catalog or object-store effect.
    ///
    /// # Errors
    ///
    /// Returns every [`Self::validate_payload_contract`] invariant, and an
    /// invariant error for a strategy this implementation phase has not
    /// activated.
    pub(super) fn validate_payload(
        task: &ForgeTaskClaim,
    ) -> Result<ForgeExecutionStage, ForgeError> {
        let stage = Self::validate_payload_contract(task)?;
        if !matches!(
            task.strategy,
            ForgeClaimStrategy::Known(strategy) if crate::forge::phase::admits_new_effect(strategy)
        ) {
            return Err(ForgeError::Invariant {
                detail: format!(
                    "Forge task strategy {} is not activated in this phase",
                    task.strategy.as_str()
                ),
            });
        }
        Ok(stage)
    }

    /// Runs one supported task under its confirmed claim.
    ///
    /// # Cancellation
    ///
    /// Two cancellation tokens scope this operation. `operation_stop` is a
    /// child of the caller's shutdown token; non-maintenance strategies observe
    /// it, so graceful shutdown cooperatively cancels them and they release
    /// cleanly. `authority_stop` is a fresh token that shutdown never reaches;
    /// the heartbeat cancels it (alongside `operation_stop`) only on genuine
    /// authority loss — claim-heartbeat failure or lease-renew loss. Maintenance
    /// strategies observe `authority_stop`, so a graceful shutdown does not
    /// cancel an in-flight Iceberg maintenance operation: it completes through
    /// to its own outcome, bounded by `iceberg_total_retry_timeout` and, past
    /// the server drain window, by the supervisor `abort_all` plus lease-expiry
    /// recovery (the accepted fallback, not asserted against). Maintenance
    /// cancellation therefore means fence loss only, which conservatively
    /// retains a possibly-committed effect for successor recovery.
    ///
    /// A cooperative cancellation observed before the durable effect (dispatch
    /// stopped mid-rewrite before its catalog commit, or a maintenance task
    /// stopped before its `prepared()` boundary) propagates unchanged as
    /// [`ForgeError::Shutdown`]; the caller [`Self::run_event_loop`] owns the single
    /// release seam and drains the claim to `retryable` through
    /// [`Self::release_cancelled_claim`] for a clean shutdown. A cancellation
    /// observed after the durable effect — the fresh catalog commit or recovered
    /// committed snapshot below, whose task row is still `running` — instead
    /// returns [`ForgeError::ShutdownRetained`] so the event loop retains it for
    /// evidence-based recovery rather than releasing it.
    ///
    /// Returns whether the requested effect settled. A base snapshot that moved
    /// past this plan cancels the task as superseded and returns `false`: the
    /// row is settled, but no effect a reader can observe was produced.
    ///
    /// # Errors
    ///
    /// Returns catalog, stale-snapshot, lifecycle, heartbeat, rewrite, evidence,
    /// object-store, fence, cancellation, or audit failures.
    /// Dispatches one fresh claim and reduces its result to durable evidence.
    ///
    /// Splits the strategy-specific dispatch and evidence reduction out of the
    /// fenced attempt so the fence, heartbeat, and cancellation seams stay one
    /// readable sequence.
    ///
    /// # Errors
    ///
    /// Returns whatever the dispatched strategy returns, including shutdown,
    /// reconciliation, catalog, and SQL errors.
    pub(super) async fn dispatch_evidence(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        table: Table,
        stop: &CancellationToken,
    ) -> Result<
        (
            ForgeTaskEvidence,
            ForgeExecutionEvidenceState,
            Option<ForgeCommittedVolume>,
        ),
        ForgeError,
    > {
        let result = self
            .dispatch_claim(ForgeDispatchRequest {
                claim,
                attempt,
                binding,
                lease,
                table,
                stop,
            })
            .await?;
        self.reduce_dispatch_result(claim, attempt, binding, lease, result, stop)
            .await
    }

    /// Reduces one dispatched result to the evidence its attempt settles with.
    ///
    /// Split out of [`Self::dispatch_evidence`] because a compaction attempt
    /// whose plans ran on the worker-wide pool produces its result outside that
    /// call and must still reduce it through exactly the same mapping.
    ///
    /// # Errors
    ///
    /// Returns the catalog, object-store, SQL, and audit failures evidence
    /// collection and snapshot-expiry completion raise.
    pub(super) async fn reduce_dispatch_result(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        result: ForgeDispatchResult,
        stop: &CancellationToken,
    ) -> Result<
        (
            ForgeTaskEvidence,
            ForgeExecutionEvidenceState,
            Option<ForgeCommittedVolume>,
        ),
        ForgeError,
    > {
        match result {
            ForgeDispatchResult::Committed(publication) => {
                if matches!(
                    claim.strategy,
                    ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion)
                ) {
                    self.forge
                        .notify_promotion_commit(
                            claim.data_tenant_id,
                            &claim.table_ref,
                            &publication.table,
                        )
                        .await;
                }
                self.committed_evidence(binding, &publication.table)
                    .await
                    .map(|evidence| {
                        (
                            evidence,
                            ForgeExecutionEvidenceState::Fresh,
                            publication.volume,
                        )
                    })
            }
            ForgeDispatchResult::Cleaned(evidence) => {
                Ok((*evidence, ForgeExecutionEvidenceState::Prepared, None))
            }
            ForgeDispatchResult::AcceptanceUnknown(unknown) => Err(ForgeError::Invariant {
                detail: format!(
                    "Forge settled operation {} while its acceptance was unknown",
                    unknown.operation_id
                ),
            }),
            ForgeDispatchResult::Terminal(terminal) => Ok(Self::terminal_evidence(terminal)),
            ForgeDispatchResult::SnapshotExpiry(result) => self
                .complete_snapshot_expiry(claim, attempt, binding, lease, *result, stop)
                .await
                .map(|(evidence, state)| (evidence, state, None)),
        }
    }

    pub(super) async fn open_rewrite_frame(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        shutdown: &CancellationToken,
    ) -> Result<OpenedFrame, ForgeError> {
        let (execution, fenced) = match self
            .prepare_fenced_attempt(claim, attempt, binding, lease, shutdown)
            .await?
        {
            FencedStart::Superseded => {
                return Ok(OpenedFrame::Complete(ForgeSettledAttempt::committed(
                    false,
                    ForgeTaskResult::Cancelled,
                )));
            }
            FencedStart::Recovered(evidence, fenced) => (
                Ok((
                    *evidence,
                    ForgeExecutionEvidenceState::RecoveredCommit,
                    None,
                )),
                fenced,
            ),
            // Compaction is the one strategy that suspends: its plans compete
            // for a budget that belongs to the worker, not to this attempt, so
            // admission and execution happen outside this frame.
            FencedStart::Open(_, fenced)
                if matches!(
                    claim.strategy,
                    ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles)
                ) =>
            {
                match self
                    .plan_rewrite_attempt(claim, attempt, binding, lease, fenced.dispatch_stop())
                    .await
                {
                    Ok(RewriteAdmission::Planned(shared, plans)) => {
                        return Ok(OpenedFrame::Planned(shared, plans, fenced));
                    }
                    Ok(RewriteAdmission::Compact(terminal)) => {
                        (Ok(Self::terminal_evidence(terminal)), fenced)
                    }
                    Err(error) => (Err(error), fenced),
                }
            }
            FencedStart::Open(table, fenced) => {
                let execution = self
                    .dispatch_evidence(
                        claim,
                        attempt,
                        binding,
                        lease,
                        table,
                        fenced.dispatch_stop(),
                    )
                    .await;
                (execution, fenced)
            }
        };
        self.settle_fenced_attempt(claim, attempt, binding, lease, fenced, execution, shutdown)
            .await
            .map(|result| OpenedFrame::Complete(ForgeSettledAttempt::committed(true, result)))
    }

    /// Returns the evidence a dispatch that decided its own terminal settles with.
    ///
    /// An expiry terminal carries the evidence its settlement derived; every
    /// other decided transition records no publication, so its evidence names
    /// no snapshot and no candidate.
    pub(super) fn terminal_evidence(
        terminal: ForgeTerminal,
    ) -> (
        ForgeTaskEvidence,
        ForgeExecutionEvidenceState,
        Option<ForgeCommittedVolume>,
    ) {
        let evidence = match &terminal {
            ForgeTerminal::Expiry(expiry) => expiry.evidence(),
            _ => ForgeTaskEvidence {
                version: FORGE_TASK_PAYLOAD_VERSION,
                committed_snapshot_id: None,
                committed_metadata_location: None,
                committed_metadata_digest: None,
                cleanup_candidates: Vec::new(),
                deleted_candidate_count: 0,
                prepared_candidate_index: None,
            },
        };
        (
            evidence,
            ForgeExecutionEvidenceState::Terminal(terminal),
            None,
        )
    }

    /// Opens one attempt's fenced frame up to the point its strategy dispatches.
    ///
    /// Everything here is the part of an attempt that must happen before any
    /// effect: the fence check, the base-snapshot decision, the durable attempt
    /// begin, and the heartbeat that keeps ownership provable while the effect
    /// runs. It is separated from settlement so a compaction attempt can hold
    /// this frame open across the worker-wide plan queue instead of owning its
    /// own dispatch inline.
    ///
    /// # Errors
    ///
    /// Returns the fence, catalog, watermark, lifecycle, and heartbeat-spawn
    /// failures the opening sequence raises. A superseded base cancels the task
    /// durably and reports [`FencedStart::Superseded`] rather than an error.
    pub(super) async fn prepare_fenced_attempt(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        shutdown: &CancellationToken,
    ) -> Result<FencedStart, ForgeError> {
        lease.require_fence().await?;
        let table = self.forge.load_table(&binding.table_ident()).await?;
        let base_matches = Self::base_snapshot_matches(&table, claim.base_snapshot_id);
        let committed_recovery = if base_matches {
            None
        } else {
            Self::find_retained_task_evidence(
                &self.forge,
                binding,
                &table,
                "forge.task_id",
                claim.task_id,
            )
            .await?
        };
        let maintenance_recovery = matches!(
            claim.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry)
        );
        if !base_matches
            && committed_recovery.is_none()
            && !Self::tolerates_base_drift(&claim.strategy)
        {
            self.cancel_superseded(claim).await?;
            // The requested effect never ran, so this is a healthy exit that
            // recorded no successful completion.
            return Ok(FencedStart::Superseded);
        }
        if matches!(
            claim.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion)
        ) {
            // A promotion plan can be cut between a sibling's Iceberg commit and
            // its SQL settlement, so a matching base proves nothing about the
            // planned rows themselves. Asking before Prepared keeps that promise
            // off a group that already landed.
            let plan = Self::promotion_plan(claim)?;
            if self
                .forge
                .classify_planned_promotion(binding, &plan, &table)
                .await?
                == PromotionPlanStatus::Superseded
            {
                self.cancel_superseded(claim).await?;
                return Ok(FencedStart::Superseded);
            }
        }
        let watermark = Self::execution_watermark(&table, claim, committed_recovery.as_ref())?;
        self.begin_attempt(claim, attempt, watermark).await?;
        lease.require_fence().await?;
        // `operation_stop` is a shutdown-sensitive child token: graceful shutdown
        // (or the post-effect drain below) cancels it, and non-maintenance
        // strategies observe it so cooperative cancel with clean release stays
        // their drain behavior. `authority_stop` is a fresh token that shutdown
        // never reaches; only genuine authority loss (claim-heartbeat failure or
        // lease-renew loss, propagated by the heartbeat) cancels it. Maintenance
        // strategies observe `authority_stop` so an in-flight Iceberg maintenance
        // operation completes through a graceful shutdown — bounded by
        // `iceberg_total_retry_timeout` and, past the drain window, by the
        // supervisor `abort_all` plus lease-expiry recovery — while still
        // conservatively retaining a possibly-committed effect on fence loss.
        let operation_stop = shutdown.child_token();
        let authority_stop = CancellationToken::new();
        let heartbeat = self.spawn_authority_heartbeat(
            lease.clone(),
            operation_stop.clone(),
            authority_stop.clone(),
        );
        let fenced = FencedAttempt {
            operation_stop,
            authority_stop,
            heartbeat,
            maintenance_recovery,
        };
        Ok(match committed_recovery {
            Some(evidence) => FencedStart::Recovered(Box::new(evidence), fenced),
            None => FencedStart::Open(table, fenced),
        })
    }

    /// Settles one fenced attempt from the outcome its dispatch produced.
    ///
    /// Owns the whole post-effect sequence: the cancellation classification
    /// that decides whether a stopped attempt is released or retained, the
    /// heartbeat join, evidence settlement, and the durable finish. It is
    /// separated from [`Self::prepare_fenced_attempt`] so a compaction attempt
    /// whose plans ran on the worker-wide queue settles through exactly the
    /// same seam as an inline one.
    ///
    /// Returns the durable result the settling transaction committed: the
    /// dispatch's decided terminal result, and otherwise the `Succeeded`
    /// transition this method's finish commits.
    ///
    /// # Errors
    ///
    /// Returns the dispatch failure, [`ForgeError::ShutdownRetained`] for a
    /// cancellation observed after a durable effect, the heartbeat's authority
    /// failure, and the evidence, audit, SQL, and fence failures settlement
    /// raises.
    ///
    /// # Panics
    ///
    /// Does not panic; a heartbeat panic is reported as
    /// [`ForgeError::Invariant`].
    #[expect(
        clippy::too_many_arguments,
        reason = "settlement needs the whole attempt frame: claim, generation, binding, fence, fenced tokens, dispatch outcome, and shutdown"
    )]
    pub(super) async fn settle_fenced_attempt(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        fenced: FencedAttempt,
        execution: Result<
            (
                ForgeTaskEvidence,
                ForgeExecutionEvidenceState,
                Option<ForgeCommittedVolume>,
            ),
            ForgeError,
        >,
        shutdown: &CancellationToken,
    ) -> Result<ForgeTaskResult, ForgeError> {
        let FencedAttempt {
            operation_stop,
            authority_stop: _,
            heartbeat,
            maintenance_recovery,
        } = fenced;
        #[cfg(not(feature = "test-support"))]
        let _ = maintenance_recovery;
        // Test-only barrier: a snapshot expiration that decided its terminal
        // transition is held here, before this worker reads shutdown, joins
        // the heartbeat, or commits that transition.
        #[cfg(feature = "test-support")]
        if maintenance_recovery
            && matches!(
                execution,
                Ok((_, ForgeExecutionEvidenceState::Terminal(_), _))
            )
        {
            self.pause_after_terminal_decision_for_test().await;
        }
        // A pre-effect cancellation surfaces as `execution == Err(Shutdown)`
        // (dispatch stopped mid-rewrite before its catalog commit, or a
        // maintenance task stopped before its `prepared()` boundary) and
        // propagates unchanged as `ForgeError::Shutdown`, which the single
        // the event loop release seam drains through `release_cancelled_claim`. The
        // post-effect cancellation at the check below instead has a durable
        // effect already committed while its task row is still `running`, so it
        // propagates as `ForgeError::ShutdownRetained` to keep the event loop from
        // matching and releasing it; it stays durable for lease-expiry recovery.
        //
        // A decided terminal transition is the exception to the shutdown
        // check: its strategy finished, so committing that transition under
        // the claim is this attempt's close whether or not shutdown arrived.
        //
        // The heartbeat is stopped and joined before anything below commits,
        // so the claim is released only after nothing renews it any more.
        let decided = matches!(
            execution,
            Ok((_, ForgeExecutionEvidenceState::Terminal(_), _))
        );
        let completion = match execution {
            Ok(evidence) if decided || !operation_stop.is_cancelled() => Ok(evidence),
            Ok(_) => Err(ForgeError::ShutdownRetained),
            Err(error) => Err(error),
        };
        operation_stop.cancel();
        heartbeat.await.map_err(|error| ForgeError::Invariant {
            detail: format!("Forge claim heartbeat panicked: {error}"),
        })??;
        let (evidence, state, volume) = completion?;
        self.settle_promotion_evidence(claim, binding, lease, &evidence, &state)
            .await?;
        self.settle_rewrite_recovery(claim, binding, lease, &state, shutdown)
            .await?;
        #[cfg(feature = "test-support")]
        self.record_rewrite_evidence(claim, &evidence);
        let result = self
            .finish_claim_execution(claim, attempt, lease, &evidence, state)
            .await?;
        Self::record_committed_volume(claim, volume);
        Ok(result)
    }

    /// Settles a rewrite whose commit was discovered rather than observed.
    ///
    /// A rewrite that lost its answer and then proved it landed never reaches
    /// its own dispatcher again, so the Prepared operation it left open would
    /// stay open forever. Routing that one case back through live
    /// reconciliation settles it from the retained snapshot — the same evidence
    /// and the same writer a takeover would have used — instead of adding a
    /// second terminal audit writer that could disagree with it.
    ///
    /// Every other strategy and every other evidence state is a no-op: their
    /// terminal transition is committed by the finish that follows.
    ///
    /// # Errors
    ///
    /// Returns the fence, SQL, catalog, and object-store failures live
    /// reconciliation raises, and [`ForgeError::Reconciliation`] when the
    /// operation cannot be settled from retained evidence.
    pub(super) async fn settle_rewrite_recovery(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        state: &ForgeExecutionEvidenceState,
        stop: &CancellationToken,
    ) -> Result<(), ForgeError> {
        if !matches!(
            claim.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles)
        ) || !matches!(state, ForgeExecutionEvidenceState::RecoveredCommit)
        {
            return Ok(());
        }
        let outcome = self
            .forge
            .reconcile_live_replacements(
                lease,
                &crate::forge::compact::ForgeTableKey {
                    tenant: claim.data_tenant_id,
                    table_ref: binding.table_ref.clone(),
                },
                binding,
                stop,
                self.forge.core.clock.now()?,
            )
            .await?;
        if outcome.pending > 0 || outcome.unresolved > 0 {
            return Err(ForgeError::Reconciliation {
                detail: format!(
                    "a recovered rewrite left {} pending and {} unresolved live operations",
                    outcome.pending, outcome.unresolved
                ),
            });
        }
        Ok(())
    }

    /// Settles one promotion's publication and terminal audit for a finished attempt.
    ///
    /// Promotion's SQL publication and terminal audit settle together, under
    /// the same fence, for every path that produced evidence: a fresh append, a
    /// recovered commit discovered on a retained snapshot, and a restarted
    /// attempt that finds its own settlement already durable. Non-promotion
    /// strategies own no publication columns, so the call is a no-op for them.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the persisted promotion
    /// parameters no longer decode, and the fence and SQL failures raised by
    /// the settlement transaction.
    pub(super) async fn settle_promotion_evidence(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        evidence: &ForgeTaskEvidence,
        state: &ForgeExecutionEvidenceState,
    ) -> Result<(), ForgeError> {
        if !matches!(
            claim.strategy,
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion)
        ) {
            return Ok(());
        }
        let plan = Self::promotion_plan(claim)?;
        let operation_id = self
            .forge
            .promotion_operation_id(binding, claim.task_id)
            .await?;
        self.forge
            .settle_promotion(
                lease,
                binding,
                ForgePromotionSettlement {
                    plan: &plan,
                    phase: match state {
                        ForgeExecutionEvidenceState::RecoveredCommit => {
                            ForgeScribePromotionPhase::Recovered
                        }
                        ForgeExecutionEvidenceState::Fresh
                        | ForgeExecutionEvidenceState::Prepared
                        | ForgeExecutionEvidenceState::Terminal(_) => {
                            ForgeScribePromotionPhase::Committed
                        }
                    },
                    operation_id,
                    base_snapshot_id: claim.base_snapshot_id,
                    committed_snapshot_id: evidence.committed_snapshot_id,
                },
            )
            .await
    }

    /// Publishes the rewrite and catalog-commit observer events for a completed
    /// execution.
    ///
    /// This runs only after the durable completion path produced evidence, so
    /// test observation cannot acknowledge or alter a task before its effect is
    /// committed. The catalog-committed event is emitted only when the evidence
    /// carries a committed snapshot.
    #[cfg(feature = "test-support")]
    pub(super) fn record_rewrite_evidence(
        &self,
        claim: &ForgeTaskClaim,
        evidence: &ForgeTaskEvidence,
    ) {
        let Some(observer) = &self.completion_observer else {
            return;
        };
        observer.record_lifecycle(ForgeLifecycleEvent::Rewritten {
            task_id: claim.task_id,
            input_count: claim.plan.inputs.len(),
        });
        if let Some(snapshot_id) = evidence.committed_snapshot_id {
            observer.record_lifecycle(ForgeLifecycleEvent::CatalogCommitted {
                task_id: claim.task_id,
                snapshot_id,
            });
        }
    }

    /// Reports the logical volume one Scribe promotion published.
    ///
    /// The claimed task's persisted estimates are the exact promotion demand:
    /// the promotion moves those already-written objects into the table
    /// unchanged. They are reported as both logical input and published output
    /// because the same objects entered and left the effect; nothing here
    /// claims Forge rewrote the bytes, and no storage metadata is reread.
    pub(super) fn promotion_volume(claim: &ForgeTaskClaim) -> ForgeCommittedVolume {
        ForgeCommittedVolume {
            input_files: u64::from(claim.estimates.files),
            input_bytes: claim.estimates.bytes,
            output_files: u64::from(claim.estimates.files),
            output_bytes: claim.estimates.bytes,
        }
    }

    /// Counts committed file and byte throughput after durable settlement.
    ///
    /// Called only once the settlement transition for this attempt commits. A
    /// decided terminal transition carries no volume, and a strategy this build
    /// does not know carries no `task_type`.
    pub(super) fn record_committed_volume(
        claim: &ForgeTaskClaim,
        volume: Option<ForgeCommittedVolume>,
    ) {
        let (Some(volume), Some(task_type)) = (volume, Self::metric_strategy(&claim.strategy))
        else {
            return;
        };
        ForgeTelemetry::record_input(task_type, volume.input_files, volume.input_bytes);
        ForgeTelemetry::record_output(task_type, volume.output_files, volume.output_bytes);
    }

    /// Refreshes final authority and commits the attempt's one terminal transition.
    ///
    /// This is the attempt's single release point: it runs after the claim
    /// heartbeat stopped, renews the claim once, and commits either the
    /// strategy's decided transition or the ordinary success for its state.
    /// Returns the result that transition committed.
    ///
    /// # Errors
    ///
    /// Returns heartbeat, fencing, evidence, audit, SQL, or replan failures.
    pub(super) async fn finish_claim_execution(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        lease: &mut ForgeLease,
        evidence: &ForgeTaskEvidence,
        state: ForgeExecutionEvidenceState,
    ) -> Result<ForgeTaskResult, ForgeError> {
        lease.require_fence().await?;
        match state {
            ForgeExecutionEvidenceState::Fresh | ForgeExecutionEvidenceState::RecoveredCommit => {
                self.persist_success(claim, attempt, lease, evidence)
                    .await?;
            }
            ForgeExecutionEvidenceState::Terminal(terminal) => {
                return self.commit_terminal(claim, attempt, lease, terminal).await;
            }
            ForgeExecutionEvidenceState::Prepared => {
                self.persist_terminal_success(
                    ForgeTaskTransition {
                        task_id: claim.task_id,
                        attempt_id: attempt,
                        owner: self.owner,
                        expected: ForgeTaskState::Prepared,
                        next: ForgeTaskState::Succeeded,
                    },
                    claim.data_tenant_id,
                    &claim.table_ref,
                    lease,
                    task_progress_effect(
                        &claim.strategy,
                        claim.base_snapshot_id,
                        &claim.plan.parameters,
                        evidence.committed_snapshot_id != Some(claim.base_snapshot_id)
                            || evidence.deleted_candidate_count > 0,
                    ),
                )
                .await?;
            }
        }
        Ok(ForgeTaskResult::Succeeded)
    }

    /// Commits one strategy's decided terminal transition.
    ///
    /// Each arm is the one statement or transaction that strategy's
    /// transition always was; only its position moved, to after the heartbeat
    /// stopped. Returns the result the transition committed.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when the claim is no longer this
    /// attempt's, and the SQL, audit, and expiry-settlement failures of the
    /// committing transition.
    pub(super) async fn commit_terminal(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        lease: &ForgeLease,
        terminal: ForgeTerminal,
    ) -> Result<ForgeTaskResult, ForgeError> {
        let running_success = ForgeTaskTransition {
            task_id: claim.task_id,
            attempt_id: attempt,
            owner: self.owner,
            expected: ForgeTaskState::Running,
            next: ForgeTaskState::Succeeded,
        };
        let authority = ForgeExpirationAuthority {
            task_id: claim.task_id,
            attempt_id: attempt,
            worker_id: self.owner,
        };
        match terminal {
            ForgeTerminal::NoOpAcknowledged {
                snapshot_id,
                commit_count,
            } => {
                self.persist_terminal_success(
                    running_success,
                    claim.data_tenant_id,
                    &claim.table_ref,
                    lease,
                    TaskProgressEffect::NoOpAcknowledged {
                        snapshot_id,
                        commit_count,
                    },
                )
                .await?;
                Ok(ForgeTaskResult::Succeeded)
            }
            ForgeTerminal::ManifestRewritten => {
                self.persist_terminal_success(
                    running_success,
                    claim.data_tenant_id,
                    &claim.table_ref,
                    lease,
                    TaskProgressEffect::Progressed,
                )
                .await?;
                Ok(ForgeTaskResult::Succeeded)
            }
            ForgeTerminal::PartitionsExpired => {
                let mut terminal = lease
                    .begin_fenced(&self.forge.core.vala, claim.data_tenant_id)
                    .await?;
                self.tasks
                    .terminal_success(
                        &mut terminal,
                        running_success,
                        &claim.table_ref,
                        TaskProgressEffect::Progressed,
                    )
                    .await
                    .map_err(ForgeError::Sql)?;
                BifrostTableMaintenanceAuthority::new(&mut terminal)
                    .announce_cut_change(CutTableRef {
                        namespace_name: &claim.table_ref.namespace,
                        table_name: &claim.table_ref.table,
                    })
                    .await
                    .map_err(ForgeError::Sql)?;
                terminal.commit().await?;
                Ok(ForgeTaskResult::Succeeded)
            }
            ForgeTerminal::OrphanPassBounded { table, frontier } => {
                if let Some(frontier) = frontier.as_deref() {
                    self.tasks
                        .checkpoint_orphan_cleanup_cursor(
                            claim.data_tenant_id,
                            &authority,
                            &table,
                            frontier,
                        )
                        .await
                        .map_err(ForgeError::Sql)?;
                }
                // A bounded pass is progress, not a failure: the same task
                // returns to the pool with its position intact and its budget
                // untouched.
                self.tasks
                    .retry(claim.task_id, attempt, self.owner, None)
                    .await
                    .map_err(ForgeError::Sql)?;
                Ok(ForgeTaskResult::Retry)
            }
            ForgeTerminal::OrphanScanComplete { table } => {
                self.tasks
                    .complete_orphan_cleanup(claim.data_tenant_id, &authority, &table)
                    .await
                    .map_err(ForgeError::Sql)?;
                Ok(ForgeTaskResult::Succeeded)
            }
            ForgeTerminal::Expiry(terminal) => {
                let result = match terminal {
                    ExpiryTerminal::Settle(_) => ForgeTaskResult::Succeeded,
                    ExpiryTerminal::Reset(_) => ForgeTaskResult::Cancelled,
                };
                self.forge.commit_expiry_terminal(terminal).await?;
                Ok(result)
            }
        }
    }

    /// Reports whether a strategy stays valid when the table has moved past
    /// its planning base.
    ///
    /// Maintenance, manifest rewrite, partition expiry, and expired cleanup
    /// are defined against the table's own history rather than against one exact input set, so an intervening
    /// writer does not supersede them: refusing them on base drift would make
    /// them unrunnable on any table that is still being written to.
    pub(super) fn tolerates_base_drift(strategy: &ForgeClaimStrategy) -> bool {
        matches!(
            strategy,
            ForgeClaimStrategy::Known(
                ForgeTaskStrategy::SnapshotExpiry
                    | ForgeTaskStrategy::ExpiredCleanup
                    | ForgeTaskStrategy::OrphanCleanup
                    | ForgeTaskStrategy::ManifestRewrite
                    | ForgeTaskStrategy::PartitionExpiry
            )
        )
    }

    /// Selects the retained snapshot protected while one claimed task runs.
    ///
    /// Normal execution protects the exact planning base. Recovery protects
    /// the task-tagged commit only when the original base has already expired.
    ///
    /// # Errors
    ///
    /// Returns reconciliation failure when neither the planning base nor the
    /// exact committed recovery snapshot remains retained.
    pub(super) fn execution_watermark(
        table: &Table,
        claim: &ForgeTaskClaim,
        committed_recovery: Option<&ForgeTaskEvidence>,
    ) -> Result<SnapshotWatermark, ForgeError> {
        if let Some(base) = table.metadata().snapshot_by_id(claim.base_snapshot_id) {
            return Ok(SnapshotWatermark {
                snapshot_id: claim.base_snapshot_id,
                timestamp_ms: base.timestamp_ms(),
            });
        }
        if claim.base_snapshot_id == 0 && table.metadata().current_snapshot_id().is_none() {
            return Ok(SnapshotWatermark {
                snapshot_id: 0,
                timestamp_ms: 0,
            });
        }
        if Self::tolerates_base_drift(&claim.strategy)
            && let Some(current) = table.metadata().current_snapshot()
        {
            return Ok(SnapshotWatermark {
                snapshot_id: current.snapshot_id(),
                timestamp_ms: current.timestamp_ms(),
            });
        }
        let evidence = committed_recovery.ok_or_else(|| ForgeError::Reconciliation {
            detail: "Forge task base snapshot is no longer retained".to_owned(),
        })?;
        let snapshot_id =
            evidence
                .committed_snapshot_id
                .ok_or_else(|| ForgeError::Reconciliation {
                    detail: "committed Forge recovery has no snapshot evidence".to_owned(),
                })?;
        let committed = table
            .metadata()
            .snapshot_by_id(snapshot_id)
            .ok_or_else(|| ForgeError::Reconciliation {
                detail: "committed Forge recovery snapshot is no longer retained".to_owned(),
            })?;
        Ok(SnapshotWatermark {
            snapshot_id: committed.snapshot_id(),
            timestamp_ms: committed.timestamp_ms(),
        })
    }

    /// Runs one claimed snapshot-expiry task through its retained owner.
    ///
    /// The plan's own validated parameters decide whether retention is due, so
    /// a claim cannot widen its scope at execution time. Live replacements are
    /// reconciled first: expiry that ran against unreconciled replacements
    /// could retire a snapshot still referenced by an in-flight rewrite. The
    /// reconciliation clock reading is taken inside this call so the
    /// reconciliation window is measured from execution, not from claim. The
    /// pass performs no deletion of its own: the exact candidates a successful
    /// expiration commits are the durable handoff an independently claimed
    /// expired-cleanup task consumes.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the validated plan parameters are
    /// not an object or the expiry intent cannot be decoded,
    /// [`ForgeError::FenceLost`] when the table lease no longer covers the
    /// commit window, [`ForgeError::Shutdown`] when authority is lost before an
    /// effect, and propagates reconciliation, catalog, SQL, audit, and clock
    /// errors from the retained expiration owner.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops before the next stage. Cancellation racing the expiry
    /// commit leaves the Prepared operation open for evidence-based recovery.
    pub(super) async fn dispatch_snapshot_expiry(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let intent = ForgeSnapshotExpiryIntent::parse(
            &claim.strategy,
            claim
                .plan
                .parameters
                .as_object()
                .ok_or_else(|| ForgeError::Invariant {
                    detail: "validated Forge snapshot-expiry parameters lost their object shape"
                        .to_owned(),
                })?,
        )
        .ok_or_else(|| ForgeError::Invariant {
            detail: "validated Forge snapshot-expiry intent could not be decoded".to_owned(),
        })?;
        let key = crate::forge::compact::ForgeTableKey {
            tenant: claim.data_tenant_id,
            table_ref: binding.table_ref.clone(),
        };
        self.forge
            .reconcile_live_replacements(lease, &key, binding, stop, self.forge.core.clock.now()?)
            .await?;
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        lease.require_fence().await?;
        if !lease.commit_window_fits(self.forge.core.config.commit_window()) {
            return Err(lease.fence_lost());
        }
        #[cfg(feature = "test-support")]
        if self
            .forge
            .core
            .expiry_controls
            .pause_expiry_submission(stop)
            .await
        {
            return Err(ForgeError::Reconciliation {
                detail:
                    "Iceberg expiry lifecycle was cancelled before its first catalog submission"
                        .to_owned(),
            });
        }
        if intent.snapshot_expiry_due {
            let terminal = self
                .forge
                .run_snapshot_expiry_for_table(
                    lease,
                    &key,
                    binding,
                    &ExpiryTaskAuthority {
                        task: claim.task_id,
                        attempt,
                        worker: self.owner,
                    },
                    self.forge.core.clock.now()?,
                    stop,
                )
                .await?
                .terminal;
            // A decided settlement or reset is the strategy's end: it returns
            // before the shutdown check so the seam commits it regardless.
            if let Some(terminal) = terminal {
                return Ok(ForgeDispatchResult::Terminal(ForgeTerminal::Expiry(
                    terminal,
                )));
            }
        }
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        let table = self.forge.load_table(&binding.table_ident()).await?;
        Ok(ForgeDispatchResult::SnapshotExpiry(Box::new(
            ForgeSnapshotExpiryResult { table },
        )))
    }

    /// Dispatches one validated task to its exact existing rewrite owner.
    ///
    /// # Errors
    ///
    /// Returns stale-snapshot, exact-input, rewrite, catalog, fencing, or
    /// unsupported-strategy failures.
    pub(super) async fn dispatch_claim(
        &self,
        request: ForgeDispatchRequest<'_>,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let ForgeDispatchRequest {
            claim,
            attempt,
            binding,
            lease,
            table,
            stop,
        } = request;
        if Self::current_snapshot_matches_task(&table, claim.task_id) {
            return Ok(ForgeDispatchResult::Committed(Box::new(
                ForgeCommittedPublication {
                    table,
                    volume: None,
                },
            )));
        }
        if !Self::base_snapshot_matches(&table, claim.base_snapshot_id)
            && !Self::tolerates_base_drift(&claim.strategy)
        {
            return Err(ForgeError::Reconciliation {
                detail: "Forge task base snapshot changed before execution".to_owned(),
            });
        }
        match &claim.strategy {
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ScribePromotion) => {
                self.dispatch_scribe_promotion(claim, attempt, binding, lease, &table, stop)
                    .await
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry) => {
                self.dispatch_snapshot_expiry(claim, attempt, binding, lease, stop)
                    .await
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles) => {
                Err(ForgeError::Invariant {
                    detail: "Forge compaction dispatches through the worker plan pool".to_owned(),
                })
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ExpiredCleanup) => {
                self.dispatch_expired_cleanup(claim, attempt, binding, lease, &table, stop)
                    .await
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::OrphanCleanup) => {
                self.dispatch_orphan_cleanup(claim, binding, lease, &table, stop)
                    .await
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::ManifestRewrite) => {
                self.dispatch_manifest_rewrite(claim, binding, lease, stop)
                    .await
            }
            ForgeClaimStrategy::Known(ForgeTaskStrategy::PartitionExpiry) => {
                self.dispatch_partition_expiry(claim, binding, lease, stop)
                    .await
            }
            _ => Err(ForgeError::Invariant {
                detail: "unsupported task passed pre-effect validation".to_owned(),
            }),
        }
    }

    /// Executes, prepares, and publishes one managed live rewrite.
    ///
    /// The ordering is the whole safety argument. The managed core runs first
    /// and publishes nothing, so the objects exist in storage while belonging
    /// to no snapshot and no reader can observe them. Only then is the exact
    /// replacement derived — from the immutable base this attempt read, never
    /// from the core's own applied-delete evidence — and only then is the
    /// Prepared audit written, before any catalog effect, naming the exact
    /// inputs and outputs a successor must reconcile.
    ///
    /// A catalog refusal that is not retryable is a *definite* conflict: the
    /// catalog answered, so the replacement certainly did not land. Exactly one
    /// retry is permitted against it, and only after reloading the table and
    /// re-deriving the base and the request against it — replaying the same
    /// replacement against a stale base is what would delete files a concurrent
    /// writer has already replaced. The deadline is captured once, before the
    /// first attempt, so a slow first attempt cannot buy the retry more time
    /// than the original commit budget allowed. Every other failure, including
    /// an uncertain one, is returned unchanged so the Prepared operation stays
    /// open for evidence-based recovery.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when the managed attempt drains before
    /// producing a publishable handoff, [`ForgeError::Reconciliation`] when the
    /// core made no progress, when the touched files do not share one time
    /// partition, or when acceptance becomes unknown,
    /// [`ForgeError::InvalidConfig`] when the configured Iceberg retry budget
    /// is not representable as a deadline, and the capacity, audit, fence,
    /// object-store, and catalog failures raised by execution, preparation, and
    /// the commit.
    pub(super) async fn plan_rewrite_attempt(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<RewriteAdmission, ForgeError> {
        self.rewrite_settlement_barrier(claim, binding, lease, stop)
            .await?;
        #[cfg(feature = "test-support")]
        self.pause_after_rewrite_settlement_for_test().await;
        let rewrite = self
            .forge
            .managed_rewrite(binding, claim.task_id, attempt, stop)?;
        let worker_max_parallelism = usize::try_from(self.config.max_task_parallelism)
            .unwrap_or(usize::MAX)
            .max(1);
        let crate::forge::managed::ForgePlannedAttempt {
            table,
            evidence,
            plans,
            policy,
        } = rewrite
            .plan_with_max_parallelism(
                Self::claim_compaction_type(claim),
                Some(worker_max_parallelism),
            )
            .await?;
        if plans.is_empty() {
            // Planning that selects nothing means the table is already
            // compact, not that this attempt failed: reporting a failure would
            // consume the attempt budget and terminalize an idle table. The
            // no-op is acknowledged against the exact snapshot and commit
            // backlog, which keeps the next planning demand honest.
            let metadata = table.metadata();
            return Ok(RewriteAdmission::Compact(ForgeTerminal::NoOpAcknowledged {
                snapshot_id: metadata.current_snapshot_id().unwrap_or(0),
                commit_count: u64::try_from(metadata.snapshots().count().saturating_sub(1))
                    .unwrap_or(u64::MAX),
            }));
        }
        Ok(RewriteAdmission::Planned(
            Arc::new(ForgeRewriteAttempt {
                rewrite: Arc::new(rewrite),
                table,
                evidence,
                policy,
                deadline: crate::forge::publication::RewritePublicationDeadline::new(
                    self.forge.core.clock.now()?,
                    self.forge.core.config.iceberg_total_retry_timeout,
                )?,
            }),
            plans,
        ))
    }

    /// Starts every queued head the worker's running budgets currently admit.
    ///
    /// Only the FIFO head is ever considered, so a plan that does not fit blocks
    /// the ones behind it rather than being skipped: that head-of-line behavior
    /// is what makes the queue's start order the planner's order across every
    /// attempt this worker holds, not just within one of them.
    ///
    /// Popping moves the plan's concrete runner out of the queue and into the
    /// future scheduled on the compaction executor, so exactly one owner holds
    /// it at every moment and the future captures nothing else of this worker.
    ///
    /// A drained worker starts nothing and instead drops the plans it has not
    /// started. That is not a lost outcome: an unstarted plan wrote nothing,
    /// holds no operation, and is ordinary planning debt the next attempt
    /// replans from the same table. The plans that did run are kept, because
    /// their publications are durable and their failures carry objects only
    /// their attempt can still name.
    ///
    /// Returns the attempts a drain or a missing runner left with nothing to
    /// join, so the caller settles them instead of waiting for a plan that will
    /// never start.
    pub(super) fn start_fitting_plans(
        &self,
        pool: &mut ForgeAttemptPool,
        shutdown: &CancellationToken,
    ) -> Vec<ForgeAttemptState> {
        if shutdown.is_cancelled() {
            return Self::drop_waiting_plans(pool);
        }
        let completion_tx = pool.completion_tx.clone();
        let mut without_runner = Vec::new();
        while let Some(popped) = pool.queue.pop() {
            let key = (popped.admission.task_id, popped.admission.plan_index);
            let Some(state) = pool.attempts.get_mut(&key.0) else {
                pool.queue.finish_running(key);
                continue;
            };
            state.queued = state.queued.saturating_sub(1);
            let Some(runner) = popped.runner else {
                // Upstream finishes the exact reservation and schedules
                // nothing. The attempt still owes an outcome for this index, so
                // the invariant violation is recorded against it directly.
                state.outcomes.push((
                    key.1,
                    Err(ForgeError::Invariant {
                        detail: format!("Forge admitted plan {} carried no runner", key.1),
                    }),
                ));
                without_runner.push(key.0);
                pool.queue.finish_running(key);
                continue;
            };
            state.running += 1;
            self.spawn_plan_runner(runner, key, completion_tx.clone(), state.open.span.clone());
        }
        let mut stranded = Vec::new();
        for task_id in without_runner {
            if pool
                .attempts
                .get(&task_id)
                .is_some_and(ForgeAttemptState::drained)
                && let Some(state) = pool.attempts.remove(&task_id)
            {
                stranded.push(state);
            }
        }
        stranded
    }

    /// Drops every unstarted plan this worker holds for a graceful drain.
    ///
    /// Returns the attempts that are left with nothing in flight, which the
    /// caller settles or releases; every other attempt still has a plan running.
    pub(super) fn drop_waiting_plans(pool: &mut ForgeAttemptPool) -> Vec<ForgeAttemptState> {
        let suspended: Vec<Uuid> = pool.attempts.keys().copied().collect();
        let mut stranded = Vec::new();
        for task_id in suspended {
            let dropped = pool.queue.cancel_waiting_task(task_id);
            let Some(state) = pool.attempts.get_mut(&task_id) else {
                continue;
            };
            if dropped > 0 {
                state.queued = state.queued.saturating_sub(dropped);
                tracing::debug!(
                    task_id = %task_id,
                    dropped,
                    running_parallelism = pool.queue.running_parallelism_sum(),
                    "Forge dropped the plans a drained attempt had not started"
                );
            }
            if state.drained()
                && let Some(state) = pool.attempts.remove(&task_id)
            {
                stranded.push(state);
            }
        }
        stranded
    }

    /// Records one keyed plan completion and reports the attempt it drained.
    ///
    /// The exact queue reservation is released before the outcome is stored, so
    /// a completion that names a key this worker does not hold is refused
    /// rather than double-crediting a budget.
    ///
    /// Returns `None` when the finished plan has siblings this worker is still
    /// running for the same attempt.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the completion's key was already
    /// released, or when it names an attempt this worker is not holding: either
    /// way the owner can no longer prove what it published.
    pub(super) fn record_plan_completion(
        pool: &mut ForgeAttemptPool,
        completion: ForgePlanCompletion,
    ) -> Result<Option<ForgeAttemptState>, ForgeError> {
        let ForgePlanCompletion { key, outcome } = completion;
        if !pool.queue.finish_running(key) {
            return Err(ForgeError::Invariant {
                detail: format!(
                    "Forge released plan {} of task {} more than once",
                    key.1, key.0
                ),
            });
        }
        let Some(state) = pool.attempts.get_mut(&key.0) else {
            return Err(ForgeError::Invariant {
                detail: format!("Forge joined plan {} of an attempt it does not hold", key.1),
            });
        };
        state.running = state.running.saturating_sub(1);
        state.outcomes.push((key.1, outcome));
        if state.drained() {
            return Ok(pool.attempts.remove(&key.0));
        }
        Ok(None)
    }

    /// Settles one attempt whose every admitted plan has drained.
    ///
    /// Reduces the per-plan results to one task result and then walks exactly
    /// the seams an inline attempt walks — evidence reduction, fenced
    /// settlement, claim settlement, and one passive observation — so a pooled
    /// attempt is indistinguishable from an inline one in durable state.
    ///
    /// The attempt-shared managed context is snapshotted exactly once here,
    /// after the last plan completion arrived and before anything is reduced,
    /// and is dropped only after settlement, the heartbeat join, the lease
    /// release, and the episode closure. A running sibling can still add to
    /// that ledger, so an earlier snapshot would name fewer objects than the
    /// attempt actually wrote and a later drop would race the ledger's readers.
    ///
    /// Returns whether the requested effect settled.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when a drain stopped every plan before
    /// any ran, and otherwise the settlement, audit, SQL, and lease-release
    /// failures that make a further claim by this owner unsafe.
    pub(super) async fn finish_admitted_attempt(
        &self,
        state: ForgeAttemptState,
        shutdown: &CancellationToken,
    ) -> Result<bool, ForgeError> {
        let ForgeAttemptState {
            open,
            attempt,
            binding,
            stage,
            mut lease,
            fenced,
            shared,
            refusals,
            outcomes,
            ..
        } = state;
        let possible_outputs = shared.rewrite.possible_outputs();
        let execution = if outcomes.is_empty() {
            Err(Self::attach_attempt_outputs(
                ForgeError::Shutdown,
                possible_outputs,
            ))
        } else {
            match Self::reduce_plan_outcomes(refusals, outcomes, possible_outputs) {
                Ok(result) => {
                    self.reduce_dispatch_result(
                        &open.claim,
                        attempt,
                        &binding,
                        &mut lease,
                        result,
                        fenced.dispatch_stop(),
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        };
        let result = self
            .settle_fenced_attempt(
                &open.claim,
                attempt,
                &binding,
                &mut lease,
                fenced,
                execution,
                shutdown,
            )
            .await
            .map(|result| ForgeSettledAttempt::committed(true, result));
        let settled = self
            .settle_claim_execution(ClaimExecutionOutcome {
                task: &open.claim,
                attempt,
                stage,
                result,
            })
            .await;
        let closed = self.close_claim_episode(open, settled).await;
        drop(shared);
        closed
    }

    /// Schedules one popped runner and returns its keyed completion to the loop.
    ///
    /// The future owns the runner and one sender clone and nothing else: it
    /// never captures this worker, so a plan cannot reach claims, readiness,
    /// recovery, or settlement while it executes. It runs inside its
    /// attempt's `episode` span, so the plan's catalog commit is a child in the
    /// same task trace rather than a separate root.
    pub(super) fn spawn_plan_runner(
        &self,
        runner: ForgeCompactionPlanRunner,
        key: crate::forge::managed::queue::ForgePlanKey,
        completion_tx: tokio::sync::mpsc::UnboundedSender<ForgePlanCompletion>,
        episode: tracing::Span,
    ) {
        let future = tracing::Instrument::instrument(
            async move {
                let outcome = runner.compact().await;
                if completion_tx
                    .send(ForgePlanCompletion { key, outcome })
                    .is_err()
                {
                    tracing::warn!(
                        task_id = %key.0,
                        plan_index = key.1,
                        "Forge plan completion could not be delivered to its worker"
                    );
                }
            },
            episode,
        );
        match &self.compaction_runtime {
            Some(handle) => {
                handle.spawn(future);
            }
            None => {
                tokio::spawn(future);
            }
        }
    }

    /// Offers one attempt's planner-ordered plans to the worker-wide queue.
    ///
    /// The pass is ordered because the queue is a FIFO: index `n` must occupy a
    /// position ahead of index `n + 1`, so offering out of order would let a
    /// later plan start before an earlier one. A pending-capacity refusal ends
    /// the pass rather than skipping to the next plan, because the budget the
    /// refused plan did not fit is worker-wide: continuing would let a smaller
    /// later sibling take the waiting slot the blocked earlier head needs, and
    /// that is exactly the head-of-line bypass the queue exists to prevent. The
    /// unoffered remainder is ordinary planning debt the next attempt replans.
    ///
    /// Every other refusal is recorded and the pass continues, because those
    /// describe the individual plan (an invalid parallelism, a duplicate key)
    /// rather than the worker's remaining room.
    ///
    /// Returns each refused plan's index and reason, in offer order.
    pub(super) fn offer_planned_rewrites(
        queue: &mut crate::forge::managed::queue::ForgeCompactionQueue,
        plans: impl IntoIterator<
            Item = (
                crate::forge::managed::queue::ForgePlanAdmission,
                Option<ForgeCompactionPlanRunner>,
            ),
        >,
    ) -> Vec<(usize, crate::forge::managed::queue::ForgePushResult)> {
        let mut refusals = Vec::new();
        for (admission, runner) in plans {
            let plan_index = admission.plan_index;
            match queue.push(admission, runner) {
                crate::forge::managed::queue::ForgePushResult::Added => {}
                refusal @ crate::forge::managed::queue::ForgePushResult::RejectedCapacity => {
                    refusals.push((plan_index, refusal));
                    break;
                }
                refusal => {
                    refusals.push((plan_index, refusal));
                }
            }
        }
        refusals
    }

    /// Reduces one attempt's per-plan refusals and outcomes to one task result.
    ///
    /// The priority is Forge's partial-progress rule and has no
    /// fall-through: any single published plan makes the task successful no
    /// matter how its siblings ended, because the commit is durable and the
    /// unfinished siblings remain ordinary planning debt for the next attempt.
    /// Only when nothing published does a failure decide the task, and then it
    /// is the *lowest plan index*'s failure — never the first to arrive, and
    /// never a severity ranking — so the same plan set always settles the same
    /// way regardless of completion order.
    ///
    /// A refusal decides only when no plan was admitted at all. The lowest
    /// refused index supplies it, which is what keeps a capacity refusal
    /// non-consuming while an invalid parallelism or duplicate key at a lower
    /// index is still reported as the invariant violation it is.
    ///
    /// # Errors
    ///
    /// Returns the deciding plan's exact failure unchanged,
    /// [`ForgeError::Capacity`] when the whole attempt was refused for
    /// capacity, and [`ForgeError::Invariant`] for a queue refusal that is an
    /// invariant violation or for an attempt that produced neither.
    pub(super) fn reduce_plan_outcomes(
        mut refusals: Vec<(usize, crate::forge::managed::queue::ForgePushResult)>,
        outcomes: Vec<(usize, Result<ForgeDispatchResult, ForgeError>)>,
        possible_outputs: Vec<crate::forge::managed::ForgeUnsettledOutput>,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let mut published = None;
        let mut committed_volume: Option<ForgeCommittedVolume> = None;
        let mut failures: Vec<(usize, ForgeError)> = Vec::new();
        for (plan_index, outcome) in outcomes {
            match outcome {
                // Reached only for a sibling of a known success, which decides
                // the task on its own; the unresolved row is left to the
                // table-wide reconciliation owner.
                Ok(ForgeDispatchResult::AcceptanceUnknown(unknown)) => {
                    failures.push((plan_index, unknown.error));
                }
                Ok(result) => {
                    // Every plan of one attempt commits its own operation, so
                    // the task's throughput is the sum of them all. Retaining
                    // only the surviving publication's own measurement would
                    // report one plan's volume for the whole attempt.
                    if let ForgeDispatchResult::Committed(publication) = &result
                        && let Some(volume) = publication.volume
                    {
                        committed_volume = Some(
                            committed_volume
                                .map_or(volume, |running| running.saturating_add(volume)),
                        );
                    }
                    published = Some(result);
                }
                Err(error) => failures.push((plan_index, error)),
            }
        }
        if let Some(mut result) = published {
            if let ForgeDispatchResult::Committed(publication) = &mut result {
                publication.volume = committed_volume;
            }
            return Ok(result);
        }
        failures.sort_by_key(|(plan_index, _)| *plan_index);
        if !failures.is_empty() {
            return Err(Self::unsettled_across_plans(failures, possible_outputs));
        }
        refusals.sort_by_key(|(plan_index, _)| *plan_index);
        match refusals.into_iter().next() {
            Some((
                plan_index,
                crate::forge::managed::queue::ForgePushResult::RejectedCapacity
                | crate::forge::managed::queue::ForgePushResult::RejectedTooLarge,
            )) => Err(ForgeError::Capacity {
                detail: format!(
                    "Forge admitted no plan of this attempt; plan {plan_index} did not fit"
                ),
            }),
            Some((plan_index, refusal)) => Err(ForgeError::Invariant {
                detail: format!("Forge admission refused plan {plan_index}: {refusal:?}"),
            }),
            None => Err(ForgeError::Invariant {
                detail: "Forge planning produced plans that were neither admitted nor refused"
                    .to_owned(),
            }),
        }
    }

    /// Reports one attempt's failure while keeping every plan's loose objects.
    ///
    /// The deciding failure is the lowest plan index's, which is what makes an
    /// attempt settle the same way regardless of completion order. Its own
    /// possible outputs are not enough, though: a sibling plan that also failed
    /// wrote objects that only this attempt can still name, and dropping them
    /// with its error would leave objects no reclaiming caller ever hears
    /// about. So the returned error carries `possible_outputs` — the one
    /// attempt-global snapshot the caller took after every plan drained.
    ///
    /// # Panics
    ///
    /// Panics when `failures` is empty, which its one caller has already
    /// excluded.
    pub(super) fn unsettled_across_plans(
        failures: Vec<(usize, ForgeError)>,
        possible_outputs: Vec<crate::forge::managed::ForgeUnsettledOutput>,
    ) -> ForgeError {
        let (_, deciding) = failures
            .into_iter()
            .next()
            .expect("the caller reduces at least one failure");
        Self::attach_attempt_outputs(deciding, possible_outputs)
    }

    /// Carries one attempt's final possible-output snapshot out with a failure.
    ///
    /// Returns `failure` unchanged when the attempt can have produced nothing,
    /// so [`ForgeError::RewriteUnsettled`] only ever appears when it names
    /// objects a caller has to reclaim. An already-wrapped failure has its
    /// per-plan set replaced by the attempt-global one, which is its superset.
    pub(super) fn attach_attempt_outputs(
        failure: ForgeError,
        possible_outputs: Vec<crate::forge::managed::ForgeUnsettledOutput>,
    ) -> ForgeError {
        if possible_outputs.is_empty() {
            return failure;
        }
        let source = match failure {
            ForgeError::RewriteUnsettled { source, .. } => source,
            other => Box::new(other),
        };
        ForgeError::RewriteUnsettled {
            source,
            possible_outputs,
        }
    }

    /// Settles every live replacement this table still owes, before any effect.
    ///
    /// The ordering is what makes ambiguity block fresh work rather than
    /// accumulate it: a rewrite planned while an earlier one may or may not
    /// have landed would be planned against a live set nobody can describe yet.
    /// Reconciliation settles a landed effect as Recovered and a provably
    /// absent one as Reset; anything it cannot settle keeps this attempt out of
    /// the catalog and the object store entirely.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Reconciliation`] when a live operation remains
    /// pending or unresolved, and the clock, fence, audit, and catalog failures
    /// reconciliation itself raises.
    pub(super) async fn rewrite_settlement_barrier(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let reconciled = self
            .forge
            .reconcile_live_replacements(
                lease,
                &crate::forge::compact::ForgeTableKey {
                    tenant: claim.data_tenant_id,
                    table_ref: binding.table_ref.clone(),
                },
                binding,
                stop,
                self.forge.core.clock.now()?,
            )
            .await?;
        if reconciled.pending > 0 || reconciled.unresolved > 0 {
            return Err(ForgeError::Reconciliation {
                detail: format!(
                    "{} pending and {} unresolved live operations block a fresh rewrite",
                    reconciled.pending, reconciled.unresolved
                ),
            });
        }
        Ok(())
    }
}
