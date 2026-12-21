#[cfg(feature = "test-support")]
use super::Ordering;
use super::{
    CancellationToken, CleanupAttempt, CleanupResume, DataTenantId, DateTime, Digest,
    ExclusiveTableAuthority, ExpiredCleanupCandidateRequest, ExpiredCleanupExemption,
    ExpiredCleanupOutcome, ExpiredCleanupPayload, FORGE_TASK_PAYLOAD_VERSION, Forge,
    ForgeClaimLimits, ForgeClaimStrategy, ForgeCleanupCandidate, ForgeCommittedPublication,
    ForgeDispatchResult, ForgeError, ForgeExecutionEvidenceState, ForgeExpirationAuthority,
    ForgeFailureClass, ForgeLease, ForgePromotionCommit, ForgePromotionSettlement,
    ForgeScribePromotionPhase, ForgeSnapshotExpiryResult, ForgeTaskClaim, ForgeTaskEvidence,
    ForgeTaskResult, ForgeTaskRowEvidence, ForgeTaskState, ForgeTaskStrategy,
    ForgeTaskTableIdentity, ForgeTaskTransition, ForgeTelemetry, ForgeTerminal, ForgeWorker,
    GcEligibility, Instant, MAINTENANCE_STRATEGIES, Map, ObjectEvidence, ScribePromotionPlan,
    Sha256, StoragePath, Table, TableMetadata, TaskProgressEffect, TenantTableBinding, Utc, Value,
    catalog_path_to_object_key, durable_task_result, failure_is_terminal, forge_data_root,
};
use crate::forge::{Duration, ForgeRoleReadiness, Uuid};

impl ForgeWorker {
    /// Converts catalog file paths into the audit row's storage paths.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when a catalog path is not a valid
    /// storage path, which would leave an audit row that cannot name the object
    /// it settled.
    pub(super) fn rewrite_audit_paths<'file>(
        files: impl IntoIterator<Item = &'file iceberg::spec::DataFile>,
    ) -> Result<Vec<StoragePath>, ForgeError> {
        files
            .into_iter()
            .map(|file| {
                StoragePath::new(file.file_path()).map_err(|error| ForgeError::Invariant {
                    detail: format!("rewrite file path is not a storage path: {error}"),
                })
            })
            .collect()
    }

    /// Prepares, revalidates, and fast-appends one Scribe promotion group.
    ///
    /// The Prepared audit transition is written before any catalog effect, so a
    /// worker that dies during the append leaves durable evidence naming the
    /// exact operation and file set a successor must reconcile. Revalidation
    /// then runs against the objects that currently exist, and only the
    /// writer's own `DataFile` values reach the catalog.
    ///
    /// A catalog refusal that is not retryable is a *definite* conflict: the
    /// catalog answered, so the append certainly did not land. Exactly one
    /// retry is permitted against it, and only after reloading the table and
    /// revalidating the durable demand again — replaying the same plan against
    /// a stale base is what would promote a file set that no longer exists.
    /// The deadline is captured once, before the first attempt, so a slow
    /// first attempt cannot buy the retry more time than the original commit
    /// budget allowed. Every other failure, including an uncertain one, is
    /// returned unchanged for evidence-based recovery.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the persisted parameters do not
    /// decode into an exact plan, [`ForgeError::InvalidConfig`] when the
    /// configured Iceberg retry budget is not representable as a deadline, and
    /// the audit, fence, object-store, and catalog failures raised by
    /// preparation, revalidation, and the commit.
    pub(super) async fn dispatch_scribe_promotion(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        table: &Table,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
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
                    phase: ForgeScribePromotionPhase::Prepared,
                    operation_id,
                    base_snapshot_id: claim.base_snapshot_id,
                    committed_snapshot_id: None,
                },
            )
            .await?;
        let deadline = self.forge.core.clock.now()?
            + chrono::Duration::from_std(self.forge.core.config.iceberg_total_retry_timeout)
                .map_err(|_| ForgeError::InvalidConfig {
                    detail: "Forge Iceberg retry timeout is not representable".to_owned(),
                })?;
        let mut reloaded: Option<Table> = None;
        let mut retried = false;
        loop {
            let base = reloaded.as_ref().unwrap_or(table);
            let data_files = self
                .forge
                .revalidate_promotion(binding, &plan, base)
                .await?;
            let conflict = match self
                .forge
                .commit_promotion(
                    lease,
                    ForgePromotionCommit {
                        table: base,
                        data_files,
                        task_id: claim.task_id,
                        attempt_id: attempt,
                        operation_id,
                    },
                    stop,
                )
                .await
            {
                Ok(committed) => {
                    return Ok(ForgeDispatchResult::Committed(Box::new(
                        ForgeCommittedPublication {
                            table: committed,
                            volume: Some(Self::promotion_volume(claim)),
                        },
                    )));
                }
                Err(ForgeError::Catalog(error)) if !error.retryable() => error,
                Err(error) => return Err(error),
            };
            let reloaded_after_conflict = self
                .forge
                .core
                .catalog
                .load_table(&binding.table_ident())
                .await
                .map_err(ForgeError::Catalog)?;
            // A refusal is only *certain non-acceptance* if this operation's
            // effect is absent from the table. A lost response looks identical
            // from here — the commit landed, the answer did not — and the
            // catalog's own duplicate check then refuses the resubmission of
            // files it already references. Reading the operation identity back
            // off the table separates the two, so an already-landed promotion
            // is never reset and never re-appended: the operation stays open
            // and a successor settles it from that same evidence.
            if ForgeWorker::find_retained_task_evidence(
                &self.forge,
                binding,
                &reloaded_after_conflict,
                "forge.operation_id",
                operation_id,
            )
            .await?
            .is_some()
            {
                return Err(ForgeError::Reconciliation {
                    detail: "Scribe promotion commit was refused after its own effect landed"
                        .to_owned(),
                });
            }
            if retried || self.forge.core.clock.now()? >= deadline {
                // A definite conflict is certain non-acceptance, so this
                // operation is closed here rather than left open for a
                // successor to reconcile a commit that never happened. No row
                // is settled: `committed_snapshot_id` stays `None`.
                self.reset_promotion_operation(claim, binding, lease, &plan, operation_id)
                    .await?;
                return Err(ForgeError::Catalog(conflict));
            }
            tracing::debug!(
                task_id = %claim.task_id,
                error = %conflict,
                "revalidating one Scribe promotion after a definite catalog conflict"
            );
            retried = true;
            reloaded = Some(reloaded_after_conflict);
        }
    }

    /// Closes one promotion operation as `Reset` after certain non-acceptance.
    ///
    /// Reached only once the catalog has definitely refused and the table has
    /// been read back without this operation's effect, so the commit certainly
    /// did not land. Closing here is what keeps a successor from reconciling a
    /// commit that never happened; `committed_snapshot_id` stays `None`
    /// because no snapshot was settled. A reset operation is never reopened:
    /// the task's next attempt resolves the next operation generation through
    /// [`Forge::promotion_operation_id`] and prepares that one instead.
    ///
    /// # Errors
    ///
    /// Returns the SQL, audit, and fence failures the promotion settlement
    /// boundary raises.
    pub(super) async fn reset_promotion_operation(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        plan: &ScribePromotionPlan,
        operation_id: Uuid,
    ) -> Result<(), ForgeError> {
        self.forge
            .settle_promotion(
                lease,
                binding,
                ForgePromotionSettlement {
                    plan,
                    phase: ForgeScribePromotionPhase::Reset,
                    operation_id,
                    base_snapshot_id: claim.base_snapshot_id,
                    committed_snapshot_id: None,
                },
            )
            .await
    }

    /// Decodes one promotion claim's persisted plan.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the parameters are not an object
    /// or do not decode into an exact, digest-consistent promotion plan.
    pub(super) fn promotion_plan(
        claim: &ForgeTaskClaim,
    ) -> Result<ScribePromotionPlan, ForgeError> {
        let parameters =
            claim
                .plan
                .parameters
                .as_object()
                .ok_or_else(|| ForgeError::Invariant {
                    detail: "Forge task parameters must be an object".to_owned(),
                })?;
        ScribePromotionPlan::from_parameters(parameters)
    }

    /// Marks one claimed task running.
    ///
    /// The transition happens before any external effect, so a worker that
    /// dies immediately after it leaves an ordinary expired claim the bounded
    /// reclaim path recovers. The caller renews the claim right after.
    ///
    /// # Errors
    ///
    /// Returns SQL failures from the durable start transition.
    pub(super) async fn begin_attempt(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        watermark: vala_sql::row_types::forge_tasks::SnapshotWatermark,
    ) -> Result<(), ForgeError> {
        self.tasks
            .start(claim.task_id, attempt, self.owner, watermark)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Persists exact cleanup evidence, deletes it with a durable cursor, then runs orphan GC.
    ///
    /// Its production span carries only closed strategy/result/role/kind fields
    /// and the scrubbed durable task and attempt UUIDs.
    ///
    /// Candidate derivation has already completed from before/after Iceberg
    /// metadata. This method records the complete ordered set as durable
    /// Prepared evidence and deletes nothing: the exact candidates are the
    /// handoff an independently claimed expired-cleanup task consumes.
    ///
    /// # Errors
    ///
    /// Returns path binding, evidence, SQL, audit, fencing, object-store, or
    /// cancellation failures. A failure retains Prepared evidence and its last
    /// committed cursor for deterministic takeover.
    pub(super) async fn complete_snapshot_expiry(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        result: ForgeSnapshotExpiryResult,
        stop: &CancellationToken,
    ) -> Result<(ForgeTaskEvidence, ForgeExecutionEvidenceState), ForgeError> {
        let started = Instant::now();
        let span = tracing::info_span!(
            "bifrost.forge.cleanup",
            kind = "expired",
            strategy = claim.strategy.as_str(),
            result = tracing::field::Empty,
            role = "forge_worker",
            task_id = %claim.task_id,
            attempt_id = %attempt,
        );
        let result = tracing::Instrument::instrument(
            self.complete_snapshot_expiry_inner(claim, attempt, binding, lease, result, stop),
            span.clone(),
        )
        .await;
        span.record(
            "result",
            if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
        );
        if result.is_ok() {
            Self::record_expired_cleanup_completion(started);
        }
        result
    }

    /// Persist and drain exact cleanup evidence after maintenance commits.
    ///
    /// # Errors
    ///
    /// Returns path binding, evidence, SQL, audit, fencing, object-store, or
    /// cancellation failures while retaining the last durable cleanup cursor.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops before the next durable or object-store effect.
    /// A delete racing cancellation may already be accepted; its idempotent
    /// candidate remains behind the durable cursor for successor replay.
    pub(super) async fn complete_snapshot_expiry_inner(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        result: ForgeSnapshotExpiryResult,
        stop: &CancellationToken,
    ) -> Result<(ForgeTaskEvidence, ForgeExecutionEvidenceState), ForgeError> {
        require_running(stop)?;
        let evidence = self.committed_evidence(binding, &result.table).await?;
        evidence.validate(false).map_err(ForgeError::Sql)?;

        require_running(stop)?;
        lease.require_fence().await?;
        let mut prepared = lease
            .begin_fenced(&self.forge.core.vala, claim.data_tenant_id)
            .await?;
        self.tasks
            .prepared(&mut prepared, claim.task_id, attempt, self.owner, &evidence)
            .await
            .map_err(ForgeError::Sql)?;
        prepared.commit().await?;
        #[cfg(feature = "test-support")]
        if self
            .forge
            .core
            .fail_after_maintenance_prepared
            .swap(false, Ordering::AcqRel)
        {
            return Err(ForgeError::Reconciliation {
                detail: "injected crash after maintenance task evidence commit".to_owned(),
            });
        }
        require_running(stop)?;
        lease.require_fence().await?;
        Ok((evidence, ForgeExecutionEvidenceState::Prepared))
    }

    /// Runs one bounded orphan-collection pass for an already-claimed task.
    ///
    /// The task row's tenant and table plus its immutable prefix and cutoff are
    /// the complete scan identity, so the first thing this does is re-bind that
    /// prefix to the table's *current* Forge recipe root. A plan naming another
    /// table's prefix, or a stale root, is refused before the lease is used and
    /// before a single object is listed.
    ///
    /// Everything destructive stays with the retained owner: listing,
    /// protection, the sorted batch, its `OrphanGc` prepare/delete/reconcile
    /// protocol, and crash recovery. What this adds is the durable scan
    /// position. After the selected batch settles, a partial pass decides to
    /// checkpoint the last completely processed key and release the task
    /// without consuming failure budget, which is what keeps a leading run of
    /// protected objects from starving the pages behind it. An exhausted prefix
    /// instead decides to clear the cursor and take the audited terminal
    /// transition. The settlement seam commits either decision after the claim
    /// heartbeat stops.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the plan is not the closed orphan
    /// contract, [`ForgeError::Invariant`]
    /// when the plan prefix is not this table's current Forge recipe root, and
    /// every lease, catalog, protection, object-store, audit, and cancellation
    /// failure the retained collection owner raises.
    ///
    /// # Cancellation
    ///
    /// Cancellation observed by the retained owner leaves any prepared batch
    /// open and does not advance the cursor; the task stays claimable by
    /// lease-expiry reclaim with its durable position unchanged.
    pub(super) async fn dispatch_orphan_cleanup(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        table: &Table,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let payload = claim
            .plan
            .orphan_cleanup_payload(ForgeTaskStrategy::OrphanCleanup, true)
            .map_err(ForgeError::Sql)?;
        let prefix = claim
            .plan
            .orphan_cleanup_prefix(true)
            .map_err(ForgeError::Sql)?;
        let expected_forge = catalog_path_to_object_key(
            table.metadata().location(),
            binding,
            &self.forge.core.warehouse,
            &forge_data_root(table.metadata().location()),
        )?;
        let expected_bulk = catalog_path_to_object_key(
            table.metadata().location(),
            binding,
            &self.forge.core.warehouse,
            &bifrost_storage::catalog::layout::bulk_data_root(table.metadata().location()),
        )?;
        let allowed = prefix == expected_forge || prefix == expected_bulk;
        if !allowed {
            return Err(ForgeError::Invariant {
                detail: format!(
                    "orphan cleanup plan prefix {prefix} is not an enabled table orphan root ({expected_forge} or {expected_bulk})"
                ),
            });
        }
        let start_after = claim
            .evidence
            .as_ref()
            .and_then(ForgeTaskRowEvidence::orphan_scan)
            .map(|cursor| cursor.start_after.clone());
        let key = crate::forge::compact::ForgeTableKey {
            tenant: claim.data_tenant_id,
            table_ref: binding.table_ref.clone(),
        };
        // The retained collector owns the scan; this route owns its
        // observation. Both the stage duration and the deleted/retained/partial
        // accounting are recorded on the failure path too, so a failed bounded
        // pass still moves its stage-failure series before the error propagates.
        let started = Instant::now();
        let result = self
            .forge
            .run_orphan_gc_for_table(
                lease,
                &key,
                binding,
                crate::forge::orphan_gc::OrphanGcScan {
                    now: self.forge.core.clock.now()?,
                    age_cutoff_ms: Some(payload.age_cutoff_ms),
                    start_after: start_after.as_deref(),
                    scan_prefix: Some(prefix),
                    task_id: Some(claim.task_id),
                },
                stop,
            )
            .await;
        let elapsed = started.elapsed();
        let outcome = result?;
        tracing::debug!(
            task_id = %claim.task_id,
            elapsed_seconds = elapsed.as_secs_f64(),
            "Forge orphan collection scan returned"
        );
        let table = self.forge.expiry_claim_table(&key, table).await?;
        Ok(ForgeDispatchResult::Terminal(if outcome.partial {
            ForgeTerminal::OrphanPassBounded {
                table,
                frontier: outcome.frontier,
            }
        } else {
            ForgeTerminal::OrphanScanComplete { table }
        }))
    }

    /// Commits one claimed manifest rewrite and decides its success from Running.
    ///
    /// The plan's inputs are the manifests the leader selected. The commit
    /// reloads the table and rewrites only the selected paths still in the
    /// head, so a manifest another commit already replaced is skipped rather
    /// than resurrected. The claim is renewed immediately before the catalog
    /// commit, and the settlement seam commits the decided success after the
    /// claim heartbeat stops. The rewrite
    /// changes no data and leaves no outputs to reconcile, so a commit whose
    /// settlement is lost needs no recovery: the expired claim is reclaimed
    /// and the next pass plans from the rewritten head.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when `stop` is cancelled before the
    /// commit, [`ForgeError::FenceLost`] when the claim lapsed, and the
    /// catalog and timeout failures of the commit.
    pub(super) async fn dispatch_manifest_rewrite(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        lease.require_fence().await?;
        let selected = self
            .forge
            .commit_manifest_rewrite(binding, claim.plan.inputs.iter().cloned().collect())
            .await?;
        tracing::info!(task_id = %claim.task_id, selected, "Forge manifest rewrite committed");
        Ok(ForgeDispatchResult::Terminal(
            ForgeTerminal::ManifestRewritten,
        ))
    }

    /// Reads a partition-expiry plan's planned cutoff from its parameters.
    pub(super) fn partition_expiry_cutoff(
        parameters: &Map<String, Value>,
    ) -> Option<DateTime<Utc>> {
        parameters
            .get(crate::forge::expiration::PARTITION_EXPIRY_CUTOFF_PARAMETER)
            .and_then(Value::as_i64)
            .and_then(DateTime::from_timestamp_millis)
    }

    /// Commits one claimed partition expiry and decides its success from Running.
    ///
    /// The plan's inputs are the data files the leader selected and its
    /// parameters the planned cutoff. The commit revalidates both against the
    /// reloaded table and the policy in force now, so it removes only files
    /// still live and still expired, possibly none. `lease` fences the single
    /// catalog submission, so an attempt that lost its claim while preparing
    /// submits nothing. Removal adds no file and leaves no output to
    /// reconcile, so a commit whose acceptance or settlement is unknown needs
    /// no recovery: a retry or the next pass selects from the changed head and
    /// finds nothing left to remove.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when `stop` is cancelled before the
    /// commit, [`ForgeError::FenceLost`] when the claim lapsed, an invariant
    /// error for a plan without a cutoff, and the policy-read, catalog and
    /// reconciliation failures of the commit.
    pub(super) async fn dispatch_partition_expiry(
        &self,
        claim: &ForgeTaskClaim,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        let cutoff = claim
            .plan
            .parameters
            .as_object()
            .and_then(Self::partition_expiry_cutoff)
            .ok_or_else(|| ForgeError::Invariant {
                detail: "partition expiry plan carries no cutoff".to_owned(),
            })?;
        let removed = self
            .forge
            .commit_partition_expiry(binding, &claim.plan.inputs, cutoff, lease, stop)
            .await?;
        tracing::info!(task_id = %claim.task_id, removed, "Forge partition expiry committed");
        Ok(ForgeDispatchResult::Terminal(
            ForgeTerminal::PartitionsExpired,
        ))
    }

    /// Runs one claimed expired-cleanup task to its drained frontier.
    ///
    /// The immutable payload is the whole work: it names the succeeded
    /// expiration this task consumes, the committed identity that expiration
    /// left behind, and the exact ordered candidates that commit made
    /// unreachable. Nothing here is re-derived from the catalog, so a task that
    /// runs much later deletes exactly the objects its handoff named or nothing
    /// at all.
    ///
    /// # Errors
    ///
    /// Returns payload-decoding, protection, path-binding, object-store,
    /// fencing, audit, SQL, or cancellation failures. Every failure leaves the
    /// durable cursor authoritative, so the exact candidate is replayed by this
    /// or a successor attempt.
    pub(super) async fn dispatch_expired_cleanup(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        binding: &TenantTableBinding,
        lease: &mut ForgeLease,
        table: &Table,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let payload = claim
            .plan
            .expired_cleanup_payload(ForgeTaskStrategy::ExpiredCleanup, true)
            .map_err(ForgeError::Sql)?;
        let cleanup = CleanupAttempt {
            task_id: claim.task_id,
            tenant: claim.data_tenant_id,
            attempt,
            binding,
        };
        let evidence = self
            .drain_expired_cleanup(
                &cleanup,
                lease,
                &payload,
                table,
                CleanupResume::default(),
                stop,
            )
            .await?;
        Ok(ForgeDispatchResult::Cleaned(Box::new(evidence)))
    }

    /// Deletes every remaining candidate through the two-phase protocol.
    ///
    /// Each candidate is handled alone and in order: take the table's
    /// exclusive authority, prepare durably, take a fresh reachability proof,
    /// submit the delete, surrender the authority, then settle. The authority
    /// transaction is the one Postgres transaction open across the
    /// object-store calls, and the lease TTL bounds it: a proof or delete still
    /// running at the bound is an unknown acceptance, so a hung store cannot
    /// block Oracle cuts on the table indefinitely. The frontier advances only
    /// for a confirmed deletion or a proven absence, so a refusal or an
    /// uncertain acceptance retains the exact candidate for replay instead of
    /// skipping it.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::CleanupRetained`] when a candidate is refused or
    /// its acceptance is unknown and its settlement deliberately left it
    /// prepared, or when an active table read refuses a later candidate's
    /// preparation; [`ForgeError::Capacity`] when an active read refuses the
    /// first preparation; plus protection, path-binding, object-store,
    /// fencing, audit, SQL, or cancellation failures.
    ///
    /// # Cancellation
    ///
    /// Cancellation observed before a delete is submitted stops the drain with
    /// the frontier intact. Cancellation racing a submitted delete is recorded
    /// as uncertainty, which retains the candidate rather than advancing past
    /// an object whose fate is unknown.
    pub(super) async fn drain_expired_cleanup(
        &self,
        attempt: &CleanupAttempt<'_>,
        lease: &mut ForgeLease,
        payload: &ExpiredCleanupPayload,
        table: &Table,
        resume: CleanupResume,
        stop: &CancellationToken,
    ) -> Result<ForgeTaskEvidence, ForgeError> {
        let started = Instant::now();
        let total =
            u32::try_from(payload.cleanup_candidates.len()).map_err(|_| ForgeError::Invariant {
                detail: "expired cleanup candidate set exceeds u32".to_owned(),
            })?;
        let authority = ForgeExpirationAuthority {
            task_id: attempt.task_id,
            attempt_id: attempt.attempt,
            worker_id: self.owner,
        };
        let key = crate::forge::compact::ForgeTableKey {
            tenant: attempt.tenant,
            table_ref: attempt.binding.table_ref.clone(),
        };
        let table = self.forge.expiry_claim_table(&key, table).await?;
        let mut prepared = resume.prepared;
        let mut index = resume.frontier;
        while index < total {
            let candidate = payload
                .cleanup_candidates
                .get(usize::try_from(index).unwrap_or(usize::MAX))
                .ok_or_else(|| ForgeError::Invariant {
                    detail: "expired cleanup cursor named an absent candidate".to_owned(),
                })?;
            // The exclusive table authority is held through this
            // candidate's delete outcome, including a resumed
            // preparation, and surrendered before settlement, which takes the
            // same row on its own connection.
            let mut authority_conn = self
                .forge
                .core
                .vala
                .tenant_conn(attempt.tenant)
                .await
                .map_err(ForgeError::Sql)?;
            let exclusive = crate::forge::table_authority::TableAuthority::new(&mut authority_conn)
                .exclusive(attempt.tenant, &attempt.binding.table_ref)
                .await?;
            if !prepared {
                require_running(stop)?;
                lease.require_fence().await?;
                self.tasks
                    .prepare_expired_cleanup_candidate(
                        attempt.tenant,
                        &exclusive,
                        ExpiredCleanupCandidateRequest {
                            authority: &authority,
                            table: &table,
                            index,
                            candidate,
                        },
                    )
                    .await
                    .map_err(ForgeError::Sql)?;
            }
            prepared = false;
            let outcome = self
                .bounded_cleanup_delete(attempt, lease, &exclusive, index, candidate, stop)
                .await;
            drop(exclusive);
            authority_conn.commit().await.map_err(ForgeError::Sql)?;
            let outcome = outcome?;
            self.tasks
                .settle_expired_cleanup_candidate(
                    attempt.tenant,
                    ExpiredCleanupCandidateRequest {
                        authority: &authority,
                        table: &table,
                        index,
                        candidate,
                    },
                    outcome,
                )
                .await
                .map_err(ForgeError::Sql)?;
            if !outcome.advances() {
                return Err(ForgeError::CleanupRetained {
                    index,
                    transition: outcome.transition_name(),
                });
            }
            index = index.saturating_add(1);
        }
        Self::record_expired_cleanup_completion(started);
        Ok(ForgeTaskEvidence {
            version: FORGE_TASK_PAYLOAD_VERSION,
            committed_snapshot_id: Some(payload.committed_snapshot_id),
            committed_metadata_location: Some(payload.committed_metadata_location.clone()),
            committed_metadata_digest: Some(payload.committed_metadata_digest.clone()),
            cleanup_candidates: payload.cleanup_candidates.clone(),
            deleted_candidate_count: total,
            prepared_candidate_index: None,
        })
    }

    /// Proves one prepared candidate is still safe to delete right now.
    ///
    /// The preparation committed before this runs, so its evidence is durable;
    /// the only transaction alive is the caller's `exclusive` table authority,
    /// which keeps every Oracle cut acquisition on this table waiting until
    /// the delete's outcome is known. The protection proof exempts exactly this task,
    /// attempt, cursor index, and candidate, so the drain's own prepared row
    /// stops protecting the object it is about to delete while every other
    /// unresolved preparation still does. `Ok(None)` reports an absence proven
    /// by a fresh stat, the only non-deleting outcome permitted to advance the
    /// cursor; `Ok(Some(path))` is the bound path the caller may delete.
    ///
    /// # Errors
    ///
    /// Returns authority-coverage, clock, protection, object-metadata,
    /// refreshed-eligibility, path-binding, cancellation, and fencing
    /// failures. Every one of them
    /// happens strictly before a deletion is constructed, so the caller settles
    /// them all as [`ExpiredCleanupOutcome::Refused`] rather than propagating.
    pub(super) async fn prove_cleanup_candidate(
        &self,
        attempt: &CleanupAttempt<'_>,
        lease: &mut ForgeLease,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        index: u32,
        candidate: &ForgeCleanupCandidate,
        stop: &CancellationToken,
    ) -> Result<Option<String>, ForgeError> {
        crate::forge::table_authority::require_covers(
            exclusive,
            attempt.tenant,
            &attempt.binding.table_ref,
        )?;
        let key = crate::forge::compact::ForgeTableKey {
            tenant: attempt.tenant,
            table_ref: attempt.binding.table_ref.clone(),
        };
        let protection = self
            .forge
            .load_expired_cleanup_protection(
                &key,
                attempt.binding,
                self.forge.core.clock.now()?,
                ExpiredCleanupExemption {
                    task_id: attempt.task_id,
                    attempt_id: attempt.attempt,
                    index,
                    candidate,
                },
                stop,
            )
            .await?;
        let path = candidate.path.as_str();
        let metadata = match self.forge.core.object_store.stat(path).await {
            Ok(metadata) => Some(metadata),
            Err(object_store::Error::NotFound { .. }) => None,
            Err(error) => return Err(ForgeError::ObjectDelete(error)),
        };
        let evidence = metadata
            .as_ref()
            .map_or(ObjectEvidence::Missing, ObjectEvidence::Present);
        match protection.expired_cleanup_eligibility(attempt.binding, path, evidence) {
            GcEligibility::Eligible => {}
            GcEligibility::Missing => return Ok(None),
            refusal => {
                return Err(ForgeError::Reconciliation {
                    detail: format!(
                        "refreshed protection refused a prepared expired-cleanup candidate: {refusal:?}"
                    ),
                });
            }
        }
        let path = attempt.binding.validate_object_path(path).ok_or_else(|| {
            ForgeError::Reconciliation {
                detail: "expired cleanup candidate escaped table binding".to_owned(),
            }
        })?;
        // The last two proofs before the irreversible effect: still running,
        // and still the fenced publication owner.
        require_running(stop)?;
        lease.require_fence().await?;
        Ok(Some(path))
    }

    /// Runs [`Self::attempt_cleanup_delete`] within the lease TTL.
    ///
    /// An Oracle cut waits on the exclusive authority this candidate holds,
    /// and the object store has no request timeout of its own, so the lease
    /// TTL bounds the hold. A proof or delete still running at the bound may
    /// already have reached the store, so it is an unknown acceptance: the
    /// candidate stays prepared for exact replay and the caller surrenders the
    /// authority.
    ///
    /// # Errors
    ///
    /// Returns what [`Self::attempt_cleanup_delete`] returns; the bound itself
    /// never fails.
    pub(super) async fn bounded_cleanup_delete(
        &self,
        attempt: &CleanupAttempt<'_>,
        lease: &mut ForgeLease,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        index: u32,
        candidate: &ForgeCleanupCandidate,
        stop: &CancellationToken,
    ) -> Result<ExpiredCleanupOutcome, ForgeError> {
        tokio::time::timeout(
            self.forge.core.config.lease_ttl,
            self.attempt_cleanup_delete(attempt, lease, exclusive, index, candidate, stop),
        )
        .await
        .unwrap_or_else(|_| {
            tracing::warn!(
                task_id = %attempt.task_id,
                index,
                "expired cleanup delete outlived the lease bound; surrendering table authority"
            );
            Ok(ExpiredCleanupOutcome::Uncertain)
        })
    }

    /// Takes one candidate's fresh proof and submits its deletion.
    ///
    /// `exclusive` is the table's live exclusive maintenance authority; the
    /// borrow lasts until this returns the delete's outcome, so no Oracle read
    /// can be admitted between the reader exclusion and the delete. The
    /// protection proof exempts exactly this task, attempt, cursor index, and
    /// candidate, so the drain's own prepared row stops protecting the object
    /// it is about to delete while every other unresolved preparation still
    /// does.
    ///
    /// # Errors
    ///
    /// Never fails for a pre-submission cause: every clock, protection,
    /// object-metadata, eligibility, path-binding, cancellation, and fencing
    /// failure observed before the deletion is constructed is normalized to
    /// [`ExpiredCleanupOutcome::Refused`] so it reaches the settlement and
    /// audit path with the candidate untouched and still prepared.
    pub(super) async fn attempt_cleanup_delete(
        &self,
        attempt: &CleanupAttempt<'_>,
        lease: &mut ForgeLease,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        index: u32,
        candidate: &ForgeCleanupCandidate,
        stop: &CancellationToken,
    ) -> Result<ExpiredCleanupOutcome, ForgeError> {
        let path = match self
            .prove_cleanup_candidate(attempt, lease, exclusive, index, candidate, stop)
            .await
        {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(ExpiredCleanupOutcome::Missing),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    task_id = %attempt.task_id,
                    attempt_id = %attempt.attempt,
                    index,
                    "expired cleanup refused a prepared candidate before submitting its delete"
                );
                return Ok(ExpiredCleanupOutcome::Refused);
            }
        };
        let deletion = self.forge.core.object_store.delete(&path);
        tokio::pin!(deletion);
        let deletion = tokio::select! {
            result = &mut deletion => result,
            () = stop.cancelled() => return Ok(ExpiredCleanupOutcome::Uncertain),
        };
        match deletion {
            Ok(()) => {
                // Counted at the delete boundary, after the fresh `Present`
                // proof, `Eligible` classification, and fence renewal that
                // `prove_cleanup_candidate` performed. Candidate settlement can
                // still fail; recovery then observes the object already absent
                // and adds nothing, so this object is counted exactly once.
                ForgeTelemetry::record_deleted_objects(ForgeTaskStrategy::ExpiredCleanup, 1);
                Ok(ExpiredCleanupOutcome::Deleted)
            }
            Err(object_store::Error::NotFound { .. }) => Ok(ExpiredCleanupOutcome::Missing),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    task_id = %attempt.task_id,
                    index,
                    "expired cleanup deletion acceptance is unknown"
                );
                Ok(ExpiredCleanupOutcome::Uncertain)
            }
        }
    }

    /// Reports the completed durable expired-cleanup obligation at its owner boundary.
    pub(super) fn record_expired_cleanup_completion(started: Instant) {
        tracing::debug!(
            elapsed_seconds = started.elapsed().as_secs_f64(),
            "Forge expired cleanup obligation completed"
        );
    }

    /// Resumes one taken-over expired-cleanup task from its durable frontier.
    ///
    /// Takeover retains the attempt generation, so the candidate a previous
    /// owner prepared is still this attempt's to settle: it is not re-prepared,
    /// its fresh proof and delete are simply retried, and the same acceptance
    /// rules decide whether the frontier moves.
    ///
    /// # Errors
    ///
    /// Returns payload-decoding, cursor, protection, object-store, fencing,
    /// audit, SQL, or cancellation failures from the shared drain owner.
    pub(super) async fn resume_expired_cleanup(
        &self,
        cleanup: CleanupAttempt<'_>,
        lease: &mut ForgeLease,
        plan: &vala_sql::row_types::forge_tasks::ForgeTaskPlan,
        table: &Table,
        evidence: &ForgeTaskEvidence,
        stop: &CancellationToken,
    ) -> Result<ForgeTaskEvidence, ForgeError> {
        let payload = plan
            .expired_cleanup_payload(ForgeTaskStrategy::ExpiredCleanup, true)
            .map_err(ForgeError::Sql)?;
        let resume = CleanupResume {
            frontier: evidence.deleted_candidate_count,
            prepared: evidence.prepared_candidate_index.is_some(),
        };
        self.drain_expired_cleanup(&cleanup, lease, &payload, table, resume, stop)
            .await
    }

    /// Starts claim renewal for one operation.
    ///
    /// Authority loss cancels BOTH the shutdown-sensitive `operation_stop` and
    /// the authority-only `authority_stop` tokens, so a maintenance strategy
    /// observing `authority_stop` still aborts on genuine fence loss even
    /// though graceful shutdown never reaches that token. Each renewal extends
    /// the task claim, which is the table's only exclusive authority, and
    /// refreshes the clock every clone of `lease` shares. The renewal loop
    /// exits cleanly when `operation_stop` is cancelled (graceful shutdown or
    /// the caller's post-effect drain).
    pub(super) fn spawn_authority_heartbeat(
        &self,
        mut lease: ForgeLease,
        operation_stop: CancellationToken,
        authority_stop: CancellationToken,
    ) -> tokio::task::JoinHandle<Result<(), ForgeError>> {
        let interval =
            (self.forge.core.config.lease_ttl / 3).min(self.forge.core.maintenance_interval);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                let beat = tokio::select! {
                    biased;
                    () = operation_stop.cancelled() => false,
                    _ = ticker.tick() => true,
                };
                if !beat {
                    return Ok(());
                }
                match lease.renew().await {
                    Ok(true) => {}
                    Ok(false) => {
                        operation_stop.cancel();
                        authority_stop.cancel();
                        return Err(lease.fence_lost());
                    }
                    Err(error) => {
                        operation_stop.cancel();
                        authority_stop.cancel();
                        return Err(error);
                    }
                }
            }
        })
    }

    /// Derives exact raw-byte metadata evidence from the returned table.
    ///
    /// # Errors
    ///
    /// Returns missing-location, path-binding, object read, or snapshot errors.
    /// Read/hash failure leaves the task Running for recovery and never stores a
    /// fabricated digest.
    pub(in crate::forge) async fn committed_evidence(
        &self,
        binding: &TenantTableBinding,
        table: &Table,
    ) -> Result<ForgeTaskEvidence, ForgeError> {
        self.forge.committed_evidence(binding, table).await
    }
}

impl Forge {
    /// Reads the exact committed snapshot, metadata location, and raw-byte digest.
    ///
    /// Every strategy that produces a durable Iceberg commit records the same
    /// three facts, so the owner of the shared object store and staging
    /// operator owns the read rather than each caller repeating it.
    ///
    /// # Errors
    ///
    /// Returns missing-location, path-binding, object read, or snapshot errors.
    /// Read/hash failure leaves the task Running for recovery and never stores a
    /// fabricated digest.
    pub(in crate::forge) async fn committed_evidence(
        &self,
        binding: &TenantTableBinding,
        table: &Table,
    ) -> Result<ForgeTaskEvidence, ForgeError> {
        let snapshot_id =
            table
                .metadata()
                .current_snapshot_id()
                .ok_or_else(|| ForgeError::Reconciliation {
                    detail: "committed Forge table has no current snapshot".to_owned(),
                })?;
        let location = table
            .metadata_location_result()
            .map_err(ForgeError::Catalog)?
            .to_owned();
        let object_path = catalog_path_to_object_key(
            table.metadata().location(),
            binding,
            &self.core.warehouse,
            &location,
        )?;
        let raw = self
            .core
            .object_store
            .read(&object_path)
            .await
            .map_err(ForgeError::ObjectStore)?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&raw)));
        let evidence = ForgeTaskEvidence {
            version: 1,
            committed_snapshot_id: Some(snapshot_id),
            committed_metadata_location: Some(location),
            committed_metadata_digest: Some(digest),
            cleanup_candidates: Vec::new(),
            deleted_candidate_count: 0,
            prepared_candidate_index: None,
        };
        evidence.validate(false).map_err(ForgeError::Sql)?;
        Ok(evidence)
    }
}

impl ForgeWorker {
    /// Locates the earliest retained metadata object whose current snapshot
    /// carries `identity` under the snapshot property `key`.
    ///
    /// The key is a parameter because the two questions this answers are not
    /// the same question. Task recovery asks whether *this task* left an
    /// effect, and has no operation to name yet. A publication asks whether
    /// *this exact operation* landed, and must not be answered by a sibling
    /// plan of the same task that published its own snapshot — which is
    /// precisely what per-plan publication makes possible.
    ///
    /// The metadata log is searched oldest-to-newest before the current
    /// location so a later property-only catalog commit cannot replace the
    /// original raw-byte evidence. Search is bounded by the configured
    /// retained-snapshot ceiling and every candidate is table-path validated.
    ///
    /// # Errors
    ///
    /// Returns catalog, object-read, path-binding, malformed metadata, or
    /// retention errors. A failure leaves the claim nonterminal and never
    /// fabricates evidence.
    pub(super) async fn find_retained_task_evidence(
        forge: &Forge,
        binding: &TenantTableBinding,
        table: &Table,
        key: &str,
        identity: Uuid,
    ) -> Result<Option<ForgeTaskEvidence>, ForgeError> {
        let mut locations = table
            .metadata()
            .metadata_log()
            .iter()
            .map(|entry| entry.metadata_file.clone())
            .collect::<Vec<_>>();
        locations.push(
            table
                .metadata_location_result()
                .map_err(ForgeError::Catalog)?
                .to_owned(),
        );
        let max_locations = forge
            .core
            .config
            .max_retained_snapshots_per_table
            .checked_add(1)
            .ok_or_else(|| ForgeError::InvalidConfig {
                detail: "Forge retained metadata search limit overflowed".to_owned(),
            })?;
        if locations.len() > max_locations {
            return Err(ForgeError::Reconciliation {
                detail: format!(
                    "retained Forge metadata search has {} locations above limit {max_locations}",
                    locations.len()
                ),
            });
        }
        for location in locations {
            let object_path = catalog_path_to_object_key(
                table.metadata().location(),
                binding,
                &forge.core.warehouse,
                &location,
            )?;
            let raw = forge
                .core
                .object_store
                .read(&object_path)
                .await
                .map_err(ForgeError::ObjectStore)?;
            let metadata = TableMetadata::read_from(table.file_io(), &location)
                .await
                .map_err(ForgeError::Catalog)?;
            if metadata.location() != table.metadata().location() {
                return Err(ForgeError::Reconciliation {
                    detail: "retained Forge metadata belongs to another table".to_owned(),
                });
            }
            let Some(snapshot) = metadata.current_snapshot() else {
                continue;
            };
            if snapshot.summary().additional_properties.get(key) != Some(&identity.to_string()) {
                continue;
            }
            if table
                .metadata()
                .snapshot_by_id(snapshot.snapshot_id())
                .is_none()
            {
                return Err(ForgeError::Reconciliation {
                    detail: "committed Forge recovery snapshot is no longer retained".to_owned(),
                });
            }
            let evidence = ForgeTaskEvidence {
                version: 1,
                committed_snapshot_id: Some(snapshot.snapshot_id()),
                committed_metadata_location: Some(location),
                committed_metadata_digest: Some(format!(
                    "sha256:{}",
                    hex::encode(Sha256::digest(&raw))
                )),
                cleanup_candidates: Vec::new(),
                deleted_candidate_count: 0,
                prepared_candidate_index: None,
            };
            evidence.validate(false).map_err(ForgeError::Sql)?;
            return Ok(Some(evidence));
        }
        Ok(None)
    }

    /// Verifies that Prepared evidence still names exact durable commit bytes.
    ///
    /// # Errors
    ///
    /// Returns reconciliation, catalog-path, object-read, or digest failures.
    pub(super) async fn verify_committed_evidence(
        &self,
        binding: &TenantTableBinding,
        table: &Table,
        evidence: &ForgeTaskEvidence,
    ) -> Result<(), ForgeError> {
        evidence.validate(true).map_err(ForgeError::Sql)?;
        let snapshot_id =
            evidence
                .committed_snapshot_id
                .ok_or_else(|| ForgeError::Reconciliation {
                    detail: "Prepared evidence has no committed snapshot".to_owned(),
                })?;
        if table.metadata().snapshot_by_id(snapshot_id).is_none() {
            return Err(ForgeError::Reconciliation {
                detail: "Prepared evidence snapshot is no longer retained".to_owned(),
            });
        }
        let location = evidence
            .committed_metadata_location
            .as_deref()
            .ok_or_else(|| ForgeError::Reconciliation {
                detail: "Prepared evidence has no committed metadata location".to_owned(),
            })?;
        let expected = evidence
            .committed_metadata_digest
            .as_deref()
            .ok_or_else(|| ForgeError::Reconciliation {
                detail: "Prepared evidence has no committed metadata digest".to_owned(),
            })?;
        let object_path = catalog_path_to_object_key(
            table.metadata().location(),
            binding,
            &self.forge.core.warehouse,
            location,
        )?;
        let raw = self
            .forge
            .core
            .object_store
            .read(&object_path)
            .await
            .map_err(ForgeError::ObjectStore)?;
        let actual = format!("sha256:{}", hex::encode(Sha256::digest(&raw)));
        if actual != expected {
            return Err(ForgeError::Reconciliation {
                detail: "Prepared metadata digest does not match exact durable bytes".to_owned(),
            });
        }
        Ok(())
    }

    /// Persists Prepared evidence and Succeeded as two audited tenant transitions.
    ///
    /// # Errors
    ///
    /// Returns tenant connection, task transition, audit, fence, or commit errors.
    pub(super) async fn persist_success(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        lease: &ForgeLease,
        evidence: &ForgeTaskEvidence,
    ) -> Result<(), ForgeError> {
        let mut prepared = lease
            .begin_fenced(&self.forge.core.vala, claim.data_tenant_id)
            .await?;
        self.tasks
            .prepared(&mut prepared, claim.task_id, attempt, self.owner, evidence)
            .await
            .map_err(ForgeError::Sql)?;
        prepared.commit().await?;

        let mut terminal = lease
            .begin_fenced(&self.forge.core.vala, claim.data_tenant_id)
            .await?;
        let progress_effect = task_progress_effect(
            &claim.strategy,
            claim.base_snapshot_id,
            &claim.plan.parameters,
            evidence.committed_snapshot_id != Some(claim.base_snapshot_id)
                || evidence.deleted_candidate_count > 0,
        );
        self.tasks
            .terminal_success(
                &mut terminal,
                ForgeTaskTransition {
                    task_id: claim.task_id,
                    attempt_id: attempt,
                    owner: self.owner,
                    expected: ForgeTaskState::Prepared,
                    next: ForgeTaskState::Succeeded,
                },
                &claim.table_ref,
                progress_effect,
            )
            .await
            .map_err(ForgeError::Sql)?;
        terminal.commit().await?;
        tracing::debug!(
            progressed = matches!(progress_effect, TaskProgressEffect::Progressed),
            "Forge task settled its durable progress effect"
        );
        Ok(())
    }

    /// Persists only the terminal transition for already-verified Prepared work.
    ///
    /// # Errors
    ///
    /// Returns tenant connection, exact lifecycle, fence, or commit errors.
    pub(super) async fn persist_terminal_success(
        &self,
        transition: ForgeTaskTransition,
        tenant: DataTenantId,
        table_ref: &ForgeTaskTableIdentity,
        lease: &ForgeLease,
        progress_effect: TaskProgressEffect,
    ) -> Result<(), ForgeError> {
        let mut terminal = lease.begin_fenced(&self.forge.core.vala, tenant).await?;
        self.tasks
            .terminal_success(&mut terminal, transition, table_ref, progress_effect)
            .await
            .map_err(ForgeError::Sql)?;
        terminal.commit().await?;
        tracing::debug!(
            progressed = matches!(progress_effect, TaskProgressEffect::Progressed),
            "Forge task settled its durable progress effect"
        );
        Ok(())
    }

    /// Terminally audits a malformed or unsupported claim before external effects.
    ///
    /// Known payloads acquire data-refusal qualification in this same Claimed to
    /// Failed transaction. The committed failure is counted before replan IO.
    ///
    /// Returns the durable result the transaction committed: a refusal for a
    /// known payload and a plain failure for an unknown one.
    ///
    /// # Errors
    ///
    /// Returns tenant transaction, lifecycle, audit, or replan errors.
    pub(super) async fn fail_before_effect(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        _detail: String,
    ) -> Result<ForgeTaskResult, ForgeError> {
        let mut conn = self
            .forge
            .core
            .vala
            .tenant_conn(claim.data_tenant_id)
            .await
            .map_err(ForgeError::Sql)?;
        self.tasks
            .terminal(
                &mut conn,
                ForgeTaskTransition {
                    task_id: claim.task_id,
                    attempt_id: attempt,
                    owner: self.owner,
                    expected: ForgeTaskState::Claimed,
                    next: ForgeTaskState::Failed,
                },
            )
            .await
            .map_err(ForgeError::Sql)?;
        let class = Self::metric_strategy(&claim.strategy).map(|_| ForgeFailureClass::DataRefusal);
        if let Some(class) = class {
            self.tasks
                .qualify_terminal_failure(&mut conn, claim.task_id, class.as_str())
                .await
                .map_err(ForgeError::Sql)?;
        }
        conn.commit().await.map_err(ForgeError::Sql)?;
        Self::record_settled_failure(claim, ForgeFailureClass::DataRefusal);
        Ok(durable_task_result((ForgeTaskState::Failed, class)).unwrap_or(ForgeTaskResult::Failed))
    }

    /// Applies the closed bounded-retry policy at the audited worker boundary.
    ///
    /// Returns the durable result the settling transition committed, or `None`
    /// when this call committed nothing: a post-effect retention, a retained
    /// prepared cleanup candidate, or a shutdown release whose claim had
    /// already advanced. Neither retention enters the generic retry, terminal,
    /// or dispatched-close transitions, whose guards accept only `claimed` or
    /// `running` rows and would report a `prepared` row as lost ownership.
    ///
    /// # Errors
    /// Returns SQL or audit errors; failure retains the fenced claim for reclaim.
    pub(super) async fn settle_execution_failure(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        error: &ForgeError,
    ) -> Result<Option<ForgeTaskResult>, ForgeError> {
        #[cfg(feature = "test-support")]
        if let Some(observer) = &self.completion_observer
            && observer.take_failure_settlement_failure()
        {
            return Err(ForgeError::Sql(vala_sql::SqlError::Conflict {
                detail: "injected Forge failure settlement failure".to_owned(),
            }));
        }
        if self.is_dispatched(claim.task_id)
            && !matches!(
                error,
                ForgeError::ShutdownRetained | ForgeError::CleanupRetained { .. }
            )
        {
            return self.close_dispatched(claim, attempt, error).await;
        }
        match error {
            ForgeError::Shutdown => Ok(self
                .release_cancelled_claim(claim.task_id, attempt)
                .await?
                .then_some(ForgeTaskResult::Retry)),
            ForgeError::Capacity { .. } => {
                self.record_capacity_refusal(claim.task_id, attempt).await?;
                Self::record_settled_failure(claim, ForgeFailureClass::CapacityRefused);
                Ok(durable_task_result((
                    ForgeTaskState::Retryable,
                    Some(ForgeFailureClass::CapacityRefused),
                )))
            }
            // A retained cleanup candidate is still `prepared` under this exact
            // attempt; its settlement already committed the only transition it
            // may make, and the prepared-task reconciliation route owns replay.
            ForgeError::ShutdownRetained | ForgeError::CleanupRetained { .. } => Ok(None),
            _ => {
                let class = error.failure_class();
                let attempts = self
                    .tasks
                    .attempt_count(claim.task_id)
                    .await
                    .map_err(ForgeError::Sql)?;
                let state = if failure_is_terminal(class, attempts) {
                    self.terminal_failure(claim, attempt, class, error.to_string())
                        .await?;
                    ForgeTaskState::Failed
                } else {
                    self.tasks
                        .retry_failure(claim.task_id, attempt, self.owner, class.as_str())
                        .await
                        .map_err(ForgeError::Sql)?;
                    ForgeTaskState::Retryable
                };
                // Emitted after the retry or terminal transaction commits, so
                // the counter never claims a failure the durable row does not
                // hold, and exactly once per settled attempt.
                Self::record_settled_failure(claim, class);
                Ok(durable_task_result((state, Some(class))))
            }
        }
    }

    /// Whether `task_id` is a leader-dispatched attempt this worker still runs.
    pub(super) fn is_dispatched(&self, task_id: Uuid) -> bool {
        self.dispatched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&task_id)
    }

    /// Settles a failed leader-dispatched attempt terminally.
    ///
    /// The leader retries a dispatched table after its Failed report, so the
    /// row must not also become `retryable`: a fair claim would then run the
    /// same work under a second owner whose result the leader never hears.
    /// Pre-effect shutdown and capacity refusal close as `cancelled`; every
    /// other failure closes as `failed` under its class. A row that already
    /// advanced past the pre-effect guard stays retained and commits nothing.
    ///
    /// # Errors
    /// Returns SQL errors from the guarded close.
    pub(super) async fn close_dispatched(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        error: &ForgeError,
    ) -> Result<Option<ForgeTaskResult>, ForgeError> {
        let class = match error {
            ForgeError::Shutdown | ForgeError::Capacity { .. } => None,
            _ => Some(error.failure_class()),
        };
        let closed = self
            .tasks
            .close_dispatched(
                claim.task_id,
                attempt,
                self.owner,
                class.map(ForgeFailureClass::as_str),
            )
            .await
            .map_err(ForgeError::Sql)?;
        if !closed {
            return Ok(None);
        }
        Ok(match class {
            Some(class) => {
                Self::record_settled_failure(claim, class);
                durable_task_result((ForgeTaskState::Failed, Some(class)))
            }
            None => Some(ForgeTaskResult::Cancelled),
        })
    }

    /// Counts one settled durable failure under its exact class.
    ///
    /// Called only after the corresponding retry, refusal, or terminal-failure
    /// transaction commits. A claim whose strategy this build does not know
    /// carries no `task_type`, so it is observed by the durable row instead.
    pub(super) fn record_settled_failure(claim: &ForgeTaskClaim, class: ForgeFailureClass) {
        if let Some(task_type) = Self::metric_strategy(&claim.strategy) {
            ForgeTelemetry::record_task_failure(task_type, class);
        }
    }

    /// Persists a non-attempt-consuming capacity refusal.
    ///
    /// # Errors
    /// Returns SQL errors when exact attempt release fails.
    pub(super) async fn record_capacity_refusal(
        &self,
        task_id: Uuid,
        attempt: Uuid,
    ) -> Result<(), ForgeError> {
        self.tasks
            .release_capacity_refused(task_id, attempt, self.owner)
            .await
            .map_err(ForgeError::Sql)
    }

    /// Persists a typed terminal failure and audit record in one transaction.
    ///
    /// # Errors
    /// Returns tenant, qualification, transition, audit, or commit failures.
    pub(super) async fn terminal_failure(
        &self,
        claim: &ForgeTaskClaim,
        attempt: Uuid,
        class: ForgeFailureClass,
        _detail: String,
    ) -> Result<(), ForgeError> {
        let mut conn = self
            .forge
            .core
            .vala
            .tenant_conn(claim.data_tenant_id)
            .await
            .map_err(ForgeError::Sql)?;
        self.tasks
            .qualify_terminal_failure(&mut conn, claim.task_id, class.as_str())
            .await
            .map_err(ForgeError::Sql)?;
        self.tasks
            .terminal(
                &mut conn,
                ForgeTaskTransition {
                    task_id: claim.task_id,
                    attempt_id: attempt,
                    owner: self.owner,
                    expected: ForgeTaskState::Running,
                    next: ForgeTaskState::Failed,
                },
            )
            .await
            .map_err(ForgeError::Sql)?;
        conn.commit().await.map_err(ForgeError::Sql)
    }

    /// Atomically cancels a superseded claim; the leader's next pass replans.
    ///
    /// # Errors
    ///
    /// Returns tenant transaction, exact lifecycle, audit, release,
    /// or commit errors. Rollback preserves the original claim for repair.
    pub(super) async fn cancel_superseded(&self, claim: &ForgeTaskClaim) -> Result<(), ForgeError> {
        let mut conn = self
            .forge
            .core
            .vala
            .tenant_conn(claim.data_tenant_id)
            .await
            .map_err(ForgeError::Sql)?;
        self.tasks
            .cancel_superseded(&mut conn, claim)
            .await
            .map_err(ForgeError::Sql)?;
        conn.commit().await.map_err(ForgeError::Sql)
    }

    /// Reports whether the loaded current snapshot is the exact task commit.
    pub(super) fn current_snapshot_matches_task(table: &Table, task_id: Uuid) -> bool {
        table.metadata().current_snapshot().is_some_and(|snapshot| {
            snapshot
                .summary()
                .additional_properties
                .get("forge.task_id")
                == Some(&task_id.to_string())
        })
    }

    /// Reports whether one table still exposes the task's exact planning base.
    pub(super) fn base_snapshot_matches(table: &Table, base_snapshot_id: i64) -> bool {
        table.metadata().current_snapshot_id()
            == (base_snapshot_id != 0).then_some(base_snapshot_id)
    }

    /// Claims the next task for one slot, honoring its maintenance reservation.
    ///
    /// A reserved maintenance slot first attempts a claim restricted to
    /// [`MAINTENANCE_STRATEGIES`]; when no maintenance task is ready it falls
    /// back to an unfiltered claim so the slot still performs compaction rather
    /// than idling. A non-reserved slot claims across every strategy directly.
    /// Both paths share the same fair-claim transaction, so tenancy admission
    /// is identical.
    ///
    /// # Errors
    ///
    /// Returns the underlying fair-claim SQL errors.
    pub(super) async fn claim_next(
        &self,
        limits: ForgeClaimLimits,
        reserved_maintenance: bool,
    ) -> Result<Option<ForgeTaskClaim>, vala_sql::SqlError> {
        if reserved_maintenance
            && let Some(claim) = self
                .tasks
                .claim_fair(self.owner, limits, Some(MAINTENANCE_STRATEGIES))
                .await?
        {
            return Ok(Some(claim));
        }
        if self
            .loop_handles
            .as_ref()
            .is_some_and(|controls| controls.stop.is_cancelled())
        {
            return Ok(None);
        }
        self.tasks.claim_fair(self.owner, limits, None).await
    }

    /// Builds the positive atomic claim limits used by every fair claim.
    ///
    /// # Errors
    ///
    /// Returns invalid configuration when the claim TTL exceeds `u32`.
    pub(super) fn claim_limits(&self) -> Result<ForgeClaimLimits, ForgeError> {
        Ok(ForgeClaimLimits {
            max_active_per_tenant: u32::try_from(self.config.per_tenant_active_cap)
                .unwrap_or(u32::MAX),
            lease_seconds: u32::try_from(self.forge.core.config.lease_ttl.as_secs()).map_err(
                |_| ForgeError::InvalidConfig {
                    detail: "Forge claim TTL exceeds u32 seconds".to_owned(),
                },
            )?,
        })
    }
}

#[cfg(feature = "test-support")]
impl Forge {
    /// Arms one supervised failure after maintenance reaches durable Prepared state.
    pub fn fail_after_maintenance_prepared_for_test(&self) {
        self.core
            .fail_after_maintenance_prepared
            .store(true, Ordering::Release);
    }
}

/// Rejects a new worker maintenance effect after shared authority is cancelled.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] after claim loss or process shutdown.
pub(super) fn require_running(stop: &CancellationToken) -> Result<(), ForgeError> {
    if stop.is_cancelled() {
        Err(ForgeError::Shutdown)
    } else {
        Ok(())
    }
}

/// Maps execution evidence onto the durable planning consequence for settlement.
#[must_use]
pub(super) fn task_progress_effect(
    strategy: &ForgeClaimStrategy,
    base_snapshot_id: i64,
    parameters: &serde_json::Value,
    progressed: bool,
) -> TaskProgressEffect {
    if progressed || strategy != &ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry) {
        return TaskProgressEffect::Progressed;
    }
    TaskProgressEffect::NoOpAcknowledged {
        snapshot_id: base_snapshot_id,
        commit_count: parameters
            .get("trigger_commit_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
    }
}

/// Clears the Forge worker readiness bit when its supervised loop stops.
///
/// Held for the whole `run` body so quarantine, registration failure, a slot
/// failure, and an unwind all clear readiness on the same path.
pub(super) struct ForgeWorkerReadinessGuard(pub(super) ForgeRoleReadiness);

impl Drop for ForgeWorkerReadinessGuard {
    /// Publishes not-ready, which also covers a stop by panic unwind.
    fn drop(&mut self) {
        publish_worker_readiness(&self.0, false);
    }
}

/// Publishes the worker's readiness and mirrors the resulting bit to its gauge.
///
/// The gauge reads the bit back after publishing rather than echoing `ready`,
/// so a role the shutdown owner already closed reports not ready.
pub(super) fn publish_worker_readiness(readiness: &ForgeRoleReadiness, ready: bool) {
    readiness.publish(ready);
    ForgeTelemetry::record_worker_ready(readiness.is_ready());
}

/// Sleeps one idle poll interval of an empty worker loop.
///
/// Returns `true` when `shutdown` interrupted the wait, so the loop stops
/// without taking new work.
pub(super) async fn idle_poll_interrupted(shutdown: &CancellationToken) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => true,
        () = tokio::time::sleep(Duration::from_millis(250)) => false,
    }
}
