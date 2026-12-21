#[cfg(any(test, feature = "test-support"))]
use super::PersistenceFaults;
use super::{
    Arc, AssembledClaim, BifrostParquetUploader, BoundedParquetArtifactSet, ClaimRuns,
    ClaimSlotWait, ClaimTakeError, Digest, DrivenClaim, DurableEvidence, FrozenMemtable, Handle,
    HashSet, ImmutableGeneration, Instrument, MemoryCategory, Mutex, ObjectStore, OperatorPool,
    PARQUET_TRANSFER_BUFFER_BYTES, ParquetObjectIdentity, Path, PersistenceCompletion,
    PersistenceJob, PersistenceRuntimeContext, PersistenceWorker, RecoveredPublication,
    ScribeError, ScribePersistenceCpuOp, ScribePersistenceCpuPool, ScribePersistenceCpuResult,
    ScribeResources, ScribeStaging, ScribeStagingRuntime, Sha256, Span, StagingClaim, StagingOrder,
    StreamIdentity, TenantTableBinding, VerifiedParquetObject, file_list_writer,
    merge_lane_threads, oneshot, record_persist_stage, record_staged_bytes,
    send_persistence_completion, staged_origin,
};

/// Scribe publication owner for streamed objects, their manifests, and restart recovery.
///
/// It owns no catalog decision: the fenced reconciler commits, and this owner
/// only records what an attempt uploaded and settles it at restart.
pub struct ScribeStageMover {
    /// Durable local namespace holding publication manifests.
    pub(super) staging: ScribeStaging,
    /// Read-back verifier for objects a committed publication names.
    pub(super) uploader: BifrostParquetUploader,
    /// Store final objects stream into.
    pub(super) objects: Arc<dyn ObjectStore>,
}

impl ScribeStageMover {
    /// Builds the mover over the WAL-root stage namespace and durable object store.
    #[must_use]
    pub fn new(wal_root: &Path, operator: Arc<dyn ObjectStore>) -> Self {
        Self {
            staging: ScribeStaging::new(wal_root),
            uploader: BifrostParquetUploader::new(Arc::clone(&operator)),
            objects: operator,
        }
    }

    /// Returns the object storage final objects stream into, driven on the
    /// current runtime.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub(crate) fn remote_objects(&self) -> crate::scribe::parquet_writer::RemoteObjects {
        crate::scribe::parquet_writer::RemoteObjects {
            objects: Arc::clone(&self.objects),
            runtime: Handle::current(),
        }
    }

    /// Describes each streamed artifact as the object its upload confirmed.
    ///
    /// Streaming already completed every upload and checked its stored
    /// length, so this reads nothing remote.
    ///
    /// # Errors
    ///
    /// Returns an internal error when an artifact was written locally rather
    /// than streamed, or its identity or checksum is malformed.
    pub(crate) fn streamed_objects(
        artifacts: &BoundedParquetArtifactSet,
    ) -> Result<Vec<VerifiedParquetObject>, ScribeError> {
        artifacts
            .iter()
            .map(|artifact| {
                if artifact.local_path.is_some() {
                    return Err(ScribeError::Internal {
                        detail: format!(
                            "Scribe object {} was written locally, not streamed",
                            artifact.object_identity
                        ),
                    });
                }
                let identity = ParquetObjectIdentity::new(artifact.object_identity.clone())
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("invalid deterministic Scribe object identity: {error}"),
                    })?;
                let mut sha256 = [0_u8; 32];
                hex::decode_to_slice(&artifact.checksum, &mut sha256).map_err(|error| {
                    ScribeError::Internal {
                        detail: format!("invalid streamed Parquet SHA-256: {error}"),
                    }
                })?;
                Ok(VerifiedParquetObject {
                    identity,
                    sha256,
                    length: artifact.file_size,
                })
            })
            .collect()
    }

    /// Persists one complete publication manifest after every object uploaded.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the rows contradict their identity or
    /// the manifest cannot be made durable.
    pub(crate) async fn persist_publication(
        &self,
        object_base: &str,
        actor_stream: StreamIdentity,
        rows: &[file_list_writer::FileListArtifactInsert],
        usage: Option<&crate::usage::UsageSummary>,
    ) -> Result<(), ScribeError> {
        self.staging
            .persist_publication(
                &Self::publication_identity(object_base),
                actor_stream,
                rows,
                usage,
            )
            .await
    }

    /// Derives the stable local publication-manifest identity for one member.
    pub(crate) fn publication_identity(object_base: &str) -> String {
        format!(
            "publication-{}",
            hex::encode(Sha256::digest(object_base.as_bytes()))
        )
    }

    /// Removes the publication manifest once its rows are committed.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the removal cannot be fsynced.
    pub(crate) async fn cleanup_published(&self, object_base: &str) -> Result<(), ScribeError> {
        self.staging
            .cleanup_publication(&Self::publication_identity(object_base))
            .await
    }

    /// Settles every durable publication manifest before WAL replay/readiness
    /// and returns the identity of every publication it committed.
    ///
    /// # Errors
    ///
    /// Returns an internal error when manifest validation, remote verification,
    /// fenced SQL convergence, or manifest cleanup fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops at the current publication. Already settled
    /// publications remain valid and the rest are retried on startup.
    #[cfg(test)]
    pub(super) async fn recover_publications(
        &self,
        reconciler: &ScribePublicationReconciler,
        memory: &ScribeResources,
    ) -> Result<HashSet<String>, ScribeError> {
        self.recover_publications_inner(reconciler, memory, false)
            .await
    }

    /// Settles every durable publication manifest while retaining committed
    /// manifests on disk until [`ScribeStagingRuntime::restore`] has durably
    /// persisted `usage_pending` (or retired the claim), then deleted via
    /// [`Self::cleanup_reconciled_publications`].
    ///
    /// # Errors
    ///
    /// Returns the first validation, verification, or reconciliation refusal.
    pub(crate) async fn recover_publications_retaining_committed(
        &self,
        reconciler: &ScribePublicationReconciler,
        memory: &ScribeResources,
    ) -> Result<HashSet<String>, ScribeError> {
        self.recover_publications_inner(reconciler, memory, true)
            .await
    }

    /// Removes durable publication manifests whose identities were reconciled
    /// and handed off to staging restoration.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a manifest removal cannot be
    /// fsynced.
    pub(crate) async fn cleanup_reconciled_publications(
        &self,
        reconciled: &HashSet<String>,
    ) -> Result<(), ScribeError> {
        for identity in reconciled {
            self.staging.cleanup_publication(identity).await?;
        }
        Ok(())
    }

    async fn recover_publications_inner(
        &self,
        reconciler: &ScribePublicationReconciler,
        memory: &ScribeResources,
        retain_committed: bool,
    ) -> Result<HashSet<String>, ScribeError> {
        let _transfer_owner = memory
            .try_reserve_maintenance(MemoryCategory::Persistence, PARQUET_TRANSFER_BUFFER_BYTES)?;
        let mut recovered = HashSet::new();
        let mut chunk = vec![0_u8; PARQUET_TRANSFER_BUFFER_BYTES];
        let publications = self.staging.recover_publications().await?;
        for publication in publications {
            let identity = publication.logical_identity.clone();
            if self
                .recover_publication(reconciler, publication, &mut chunk, retain_committed)
                .await?
            {
                recovered.insert(identity);
            }
        }
        Ok(recovered)
    }

    /// Settles one validated durable publication; returns whether it committed.
    ///
    /// `vala.file_list` is read first:
    ///
    /// - a committed set has its objects read back, then the identical
    ///   publication replays and its manifest is removed;
    /// - an absent set is discarded: its objects are unpublished, and the
    ///   claim resumes from its staged runs or retained WAL, which stayed
    ///   authoritative, and writes them again;
    /// - a partial or contradicting set fails closed, leaving the manifest
    ///   for an operator.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the publication state cannot be read or
    /// conflicts, a committed object fails verification, the replay is not
    /// known committed, or the manifest cannot be removed.
    ///
    /// # Cancellation
    ///
    /// Cancellation leaves the manifest for the next startup attempt.
    pub(super) async fn recover_publication(
        &self,
        reconciler: &ScribePublicationReconciler,
        publication: RecoveredPublication,
        chunk: &mut [u8],
        retain_committed: bool,
    ) -> Result<bool, ScribeError> {
        tracing::debug!(
            source_stream = %publication.actor_stream,
            recovery_actor = %reconciler.actor_stream,
            publication = %publication.logical_identity,
            "settling a durable Scribe publication under the active replacement fence"
        );
        match reconciler.publication_state(&publication.rows).await? {
            file_list_writer::ArtifactSetPublication::Conflict => Err(ScribeError::Internal {
                detail: "recovered Scribe publication contradicts the file list".to_owned(),
            }),
            file_list_writer::ArtifactSetPublication::Absent => {
                self.staging
                    .cleanup_publication(&publication.logical_identity)
                    .await?;
                Ok(false)
            }
            file_list_writer::ArtifactSetPublication::Committed => {
                for row in &publication.rows {
                    let identity =
                        ParquetObjectIdentity::new(row.file_path.clone()).map_err(|error| {
                            ScribeError::Internal {
                                detail: format!(
                                    "invalid recovered Scribe object identity: {error}"
                                ),
                            }
                        })?;
                    let mut sha256 = [0_u8; 32];
                    hex::decode_to_slice(&row.file_checksum, &mut sha256).map_err(|error| {
                        ScribeError::Internal {
                            detail: format!("invalid recovered Scribe checksum: {error}"),
                        }
                    })?;
                    let length =
                        u64::try_from(row.file_size).map_err(|_| ScribeError::Internal {
                            detail: "recovered Scribe object size is negative".to_owned(),
                        })?;
                    self.uploader
                        .verify_published(&identity, sha256, length, chunk)
                        .await
                        .map_err(|error| ScribeError::Internal {
                            detail: format!("recovered Scribe object failed verification: {error}"),
                        })?;
                }
                match reconciler
                    .publish(&publication.rows, publication.usage.as_ref())
                    .await
                {
                    ScribePublicationOutcome::Committed(_) => {
                        if !retain_committed {
                            self.staging
                                .cleanup_publication(&publication.logical_identity)
                                .await?;
                        }
                        Ok(true)
                    }
                    ScribePublicationOutcome::KnownNotCommitted(error)
                    | ScribePublicationOutcome::UnknownCommitOutcome(error) => Err(error),
                }
            }
        }
    }
}

/// Move-owned terminal guard for one durable Scribe visibility publication.
#[derive(Debug)]
pub(crate) struct VisibilityPublishGuard {
    /// Production span retained until the durable lifecycle reaches one terminal.
    pub(super) span: tracing::Span,
    /// Fallback terminal recorded when the owner is dropped before explicit completion.
    pub(super) drop_outcome: &'static str,
    /// Whether an explicit terminal has already been recorded.
    pub(super) terminal: bool,
}

impl VisibilityPublishGuard {
    /// Starts one production visibility publication with failure as the pre-commit fallback.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            span: tracing::info_span!(
                "bifrost.scribe.visibility.publish",
                tenant = tracing::field::Empty,
                table = tracing::field::Empty,
                shard_id = tracing::field::Empty,
                generation = tracing::field::Empty,
                outcome = tracing::field::Empty
            ),
            drop_outcome: "failed",
            terminal: false,
        }
    }

    /// Records the generation this publication persists on its span.
    ///
    /// The scrubbed tenant/table pair, shard, and member generation correlate
    /// the publication with the write trace and the durable staged member.
    pub(super) fn correlate(&self, generation: &ImmutableGeneration) {
        self.span
            .record("tenant", tracing::field::display(&generation.table_key.0));
        self.span
            .record("table", tracing::field::display(&generation.table_key.1));
        self.span.record("shard_id", generation.shard_id);
        self.span.record("generation", generation.generation_id.0);
    }

    /// Returns the publication span so persistence work runs inside it.
    pub(super) fn span(&self) -> &Span {
        &self.span
    }

    /// Changes abandonment after successful pre-commit into cancellation.
    pub(crate) fn arm_cancellation(&mut self) {
        self.drop_outcome = "cancelled";
    }

    /// Records the exact successful lifecycle terminal once.
    pub(crate) fn succeed(&mut self) {
        self.finish("success");
    }

    /// Records the exact failed lifecycle terminal once.
    pub(crate) fn fail(&mut self) {
        self.finish("failed");
    }

    /// Records the exact cancelled lifecycle terminal once.
    pub(crate) fn cancel(&mut self) {
        self.finish("cancelled");
    }

    /// Records one terminal outcome while preventing double terminalization.
    pub(super) fn finish(&mut self, outcome: &'static str) {
        if !self.terminal {
            self.span.record("outcome", outcome);
            self.terminal = true;
        }
    }
}

impl Drop for VisibilityPublishGuard {
    /// Records abandonment or task cancellation before closing the production span.
    fn drop(&mut self) {
        if !self.terminal {
            self.span.record("outcome", self.drop_outcome);
            self.terminal = true;
        }
    }
}

/// Closed publication classification controlling cleanup and WAL authority.
#[derive(Debug)]
pub enum ScribePublicationOutcome {
    /// The complete artifact set committed or replayed exactly.
    Committed(file_list_writer::FileListArtifactSetOutcome),
    /// Failure occurred before the first COMMIT attempt and exact uploads may be removed.
    KnownNotCommitted(ScribeError),
    /// A COMMIT-capable transaction returned an error and all authority must be retained.
    UnknownCommitOutcome(ScribeError),
}

/// Concrete owner that retries the identical fenced full-set transaction.
#[derive(Clone)]
pub struct ScribePublicationReconciler {
    /// Existing audited operator capability used for every retry.
    pub(super) operator_pool: OperatorPool,
    /// Replacement actor whose membership fence authorizes publication.
    pub(super) actor_stream: StreamIdentity,
    /// Deterministic post-COMMIT response fault used by integration proofs.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) faults: PersistenceFaults,
}

impl ScribePublicationReconciler {
    /// Constructs the sole publication reconciler for one persistence worker.
    #[must_use]
    pub(crate) fn new(
        operator_pool: OperatorPool,
        actor_stream: StreamIdentity,
        #[cfg(any(test, feature = "test-support"))] faults: PersistenceFaults,
    ) -> Self {
        Self {
            operator_pool,
            actor_stream,
            #[cfg(any(test, feature = "test-support"))]
            faults,
        }
    }

    /// Reads every table publication revision this node has committed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the read fails.
    pub(crate) async fn node_publication_revisions(
        &self,
    ) -> Result<Vec<((wyrd_spec::DataTenantId, crate::catalog::TableRef), i64)>, ScribeError> {
        file_list_writer::node_publication_revisions(
            &self.operator_pool,
            self.actor_stream.node_id.as_uuid(),
        )
        .await
        .map_err(ScribeError::from)
    }

    /// Reports whether the test fault injector refuses the next claim
    /// retirement after its commit landed.
    ///
    /// Compiled only for tests and `test-support`; production has no injector.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fail_claim_retirement(&self, table_name: &str) -> bool {
        self.faults.take_claim_retirement(table_name)
    }

    /// Reads what `vala.file_list` already records for one full set,
    /// without writing or fencing.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the set is malformed or the read fails.
    pub(crate) async fn publication_state(
        &self,
        rows: &[file_list_writer::FileListArtifactInsert],
    ) -> Result<file_list_writer::ArtifactSetPublication, ScribeError> {
        file_list_writer::artifact_set_publication(&self.operator_pool, rows)
            .await
            .map_err(ScribeError::from)
    }

    /// Attempts or reconciles one exact full-set publication and its usage
    /// contribution.
    ///
    /// Any error is conservatively unknown because the SQL owner crosses the
    /// COMMIT boundary internally; callers retain objects and WAL authority.
    pub(crate) async fn publish(
        &self,
        rows: &[file_list_writer::FileListArtifactInsert],
        usage: Option<&crate::usage::UsageSummary>,
    ) -> ScribePublicationOutcome {
        #[cfg(any(test, feature = "test-support"))]
        let publication_barrier = self.faults.take_publication_barrier(rows);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(barrier) = &publication_barrier {
            barrier.pause_before_publication().await;
        }
        match file_list_writer::insert_artifact_set_fenced(
            &self.operator_pool,
            self.actor_stream,
            rows,
            usage,
        )
        .await
        {
            Ok(outcome) => {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(barrier) = &publication_barrier {
                    barrier.pause_after_publication().await;
                }
                #[cfg(any(test, feature = "test-support"))]
                if self
                    .faults
                    .take_post_commit_client_error(rows.first().map_or("", |row| &row.table_name))
                {
                    return ScribePublicationOutcome::UnknownCommitOutcome(ScribeError::Internal {
                        detail: "test client lost the committed publication response".to_owned(),
                    });
                }
                ScribePublicationOutcome::Committed(outcome)
            }
            Err(error) => ScribePublicationOutcome::UnknownCommitOutcome(ScribeError::from(error)),
        }
    }
}

impl PersistenceWorker {
    /// Reports whether the test fault injector refuses the next SQL commit.
    ///
    /// Compiled only for tests and `test-support`; production has no injector.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(super) fn fail_before_sql_commit(&self) -> bool {
        self.faults.take_sql_commit()
    }

    /// Builds a persistence worker from its complete durable dependencies.
    ///
    /// `staging` pairs the pod's staged lifecycle owner with its claim budget
    /// (the persistence worker count `build_staging` sizes the assembler
    /// with). Also starts the worker's own claim-merge lane: it queues up to
    /// the budget and runs merges on the effective CPUs the persistence lane
    /// does not already occupy (see [`merge_lane_threads`]).
    ///
    /// # Panics
    ///
    /// Panics if the claim-merge threads cannot be started.
    pub(super) fn new(
        operator_pool: Option<OperatorPool>,
        failures: Arc<Mutex<Vec<String>>>,
        context: PersistenceRuntimeContext,
        (staging, claim_budget): (Option<Arc<ScribeStagingRuntime>>, usize),
    ) -> Self {
        let claim_budget = claim_budget.max(1);
        let merge_threads = merge_lane_threads(
            context.memory.effective_cpu(),
            context.persistence_cpu.thread_count(),
            claim_budget,
        );
        Self {
            operator_pool,
            catalog: context.catalog,
            failures,
            actor_stream: context.actor_stream,
            persistence_cpu: context.persistence_cpu,
            assembly_cpu: ScribePersistenceCpuPool::new_with_capacity(merge_threads, claim_budget),
            claim_budget,
            memory: context.memory,
            geometry: context.geometry,
            staging_file_publisher: context.staging_file_publisher,
            #[cfg(any(test, feature = "test-support"))]
            faults: context.faults,
            staging,
        }
    }

    /// Processes one queued generation and reports completion to its shard.
    ///
    /// The method performs the ordered persistence stages and always sends a
    /// completion outcome back to the owning shard.
    /// A failed stage leaves the immutable generation retained for retry; an
    /// interrupted task may have already written an idempotent object or SQL
    /// row and is reconciled by replay.
    ///
    /// # Errors
    ///
    /// Persistence errors are captured in the completion sent to the shard;
    /// channel delivery failure is recorded as a dropped completion metric.
    ///
    /// # Cancellation
    ///
    /// Cancellation can occur after object or SQL side effects. The shard keeps
    /// the generation pending and WAL replay reconciles any partial progress.
    pub(super) async fn process_job(&self, mut job: PersistenceJob) {
        let mut visibility = VisibilityPublishGuard::new();
        visibility.arm_cancellation();
        let generation = Arc::clone(&job.generation);
        visibility.correlate(&generation);
        tracing::debug!(
            generation_id = generation.generation_id.0,
            seal_key = %generation.seal_key,
            wal_lsn_min = generation.wal_lsn_min.as_u64(),
            wal_lsn_max = generation.wal_lsn_max.as_u64(),
            "persisting immutable Scribe generation"
        );
        let order = std::mem::take(&mut job.order);
        let result = self
            .persist_generation(&generation, &job, order)
            .instrument(visibility.span().clone())
            .await;
        let status = if result.is_ok() {
            "published"
        } else {
            #[cfg(any(test, feature = "test-support"))]
            if let Err(error) = &result
                && let Ok(mut last_error) = self.faults.last_error.lock()
            {
                *last_error = Some(error.to_string());
            }
            "failed"
        };
        if let Err(error) = &result {
            visibility.span().in_scope(|| {
                tracing::warn!(
                    error = %error,
                    seal_key = %generation.seal_key,
                    "Scribe generation staging failed"
                );
            });
            if let Ok(mut failures) = self.failures.lock() {
                failures.push(error.to_string());
            }
        }
        metrics::counter!("bifrost_scribe_persistence_jobs_total", "status" => status).increment(1);
        let published_at = std::time::Instant::now();
        metrics::histogram!("bifrost_scribe_persistence_publication_seconds").record(
            published_at
                .duration_since(generation.closed_at)
                .as_secs_f64(),
        );
        let publication_succeeded = result.is_ok();
        let replay_identity = generation
            .replay_identity
            .lock()
            .ok()
            .and_then(|mut identity| identity.take());
        let completion = match result {
            Ok(evidence) => PersistenceCompletion {
                generation_id: generation.generation_id,
                durable: Some(evidence),
                wal_segments: generation.wal_segments.clone(),
                arrow_bytes: generation.arrow_bytes,
                replay_identity,
                error: None,
            },
            Err(error) => PersistenceCompletion {
                generation_id: generation.generation_id,
                durable: None,
                wal_segments: generation.wal_segments.clone(),
                arrow_bytes: generation.arrow_bytes,
                replay_identity,
                error: Some(error.to_string()),
            },
        };
        self.deliver_completion(job, completion, visibility, publication_succeeded)
            .await;
    }

    /// Persists one immutable generation through the durable staging owner,
    /// in its seal key's `order`.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for any persistence-stage failure.
    pub(super) async fn persist_generation(
        &self,
        generation: &Arc<ImmutableGeneration>,
        job: &PersistenceJob,
        order: StagingOrder,
    ) -> Result<DurableEvidence, ScribeError> {
        self.persist_once(generation, &job.binding, order).await
    }

    /// Delivers one completion to the owning shard and resolves its visibility span.
    ///
    /// Emits `completion_send` and `visibility_ack` stage events around the two
    /// awaits so a worker parked in mailbox delivery or in the shard
    /// acknowledgment is identifiable from logs. A failed delivery increments
    /// the dropped-completion counter and warns, because the owning shard can no
    /// longer retire the generation; the visibility span is then failed or
    /// cancelled by [`finish_visibility_publication`].
    pub(super) async fn deliver_completion(
        &self,
        mut job: PersistenceJob,
        completion: PersistenceCompletion,
        visibility: VisibilityPublishGuard,
        publication_succeeded: bool,
    ) {
        let generation_id = job.generation.generation_id.0;
        let (visibility_result_tx, visibility_result_rx) = oneshot::channel();
        tracing::debug!(
            generation_id,
            stage = "completion_send",
            "persist stage start"
        );
        let completion_delivered =
            send_persistence_completion(&mut job, completion, visibility_result_tx).await;
        tracing::debug!(
            generation_id,
            stage = "visibility_ack",
            "persist stage start"
        );
        let ack_started = std::time::Instant::now();
        finish_visibility_publication(
            visibility,
            publication_succeeded,
            completion_delivered,
            visibility_result_rx,
        )
        .await;
        record_persist_stage("visibility_ack", ack_started);
        tracing::debug!(generation_id, "persistence job finished");
    }

    /// Makes one generation durable and returns what now holds its rows.
    ///
    /// A generation whose Arrow bytes reach the staging target publishes as
    /// its own direct claim (see [`Self::publish_direct`]); every other one is
    /// staged as a member. The ordering is the durable contract. The generation's rows are sorted,
    /// encoded, fsynced and preflighted onto the staging volume, the staged
    /// record that makes them a query source is published — which is what
    /// allows the WAL behind those rows to be retired, because the record's
    /// WAL range is replay's watermark for them (see [`crate::scribe::manifest`]).
    /// A generation pipelined behind an earlier one of its seal key publishes
    /// its staged record only after that one's (see [`StagingOrder`]). Assembly and fenced publication are not part of this
    /// path: the server's publisher tick publishes due claims through
    /// [`PersistenceRuntime::publish_due`], so a claim merge never holds a
    /// generation, its shard, or shutdown's final flush.
    ///
    /// Each costed stage records its elapsed time into
    /// `bifrost_scribe_persist_stage_seconds{stage}` via [`record_persist_stage`]
    /// and emits a `persist stage start` debug event before it begins, so a
    /// worker parked mid-stage is identifiable from logs: the last emitted stage
    /// for a generation is the stage that never completed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when this pod owns no staging capability, when
    /// the recipe cannot be resolved, when the previous generation of the
    /// seal key failed, or when staging or record publication fails.
    ///
    /// # Cancellation
    ///
    /// Cancellation before the staged record leaves a member directory that
    /// startup cleanup removes. Cancellation after it leaves a durable member
    /// that a later claim publishes.
    pub(super) async fn persist_once(
        &self,
        generation: &Arc<ImmutableGeneration>,
        binding: &TenantTableBinding,
        order: StagingOrder,
    ) -> Result<DurableEvidence, ScribeError> {
        let generation_id = generation.generation_id.0;
        let frozen = generation.frozen_snapshot();
        let staging = self.staging()?;
        let writable = self
            .memory
            .category_bytes(MemoryCategory::Active)
            .saturating_add(self.memory.category_bytes(MemoryCategory::Immutable));
        let under_pressure = self
            .geometry
            .memtable_pressure_release_bytes(writable)
            .is_some();
        let evidence = if staging.publishes_directly(&frozen, under_pressure) {
            self.publish_direct(&staging, generation, binding, &frozen, order.predecessor)
                .await?;
            DurableEvidence::Published
        } else {
            DurableEvidence::Staged(
                self.stage_member(generation, binding, &frozen, order.predecessor)
                    .await?,
            )
        };
        if let Some(successor) = order.successor {
            let _ = successor.send(());
        }
        tracing::debug!(generation_id, "generation is durable");
        Ok(evidence)
    }

    /// Resolves the registered write recipe one frozen generation encodes
    /// under.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the operator capability is absent or the
    /// recipe cannot be resolved.
    pub(super) async fn resolve_recipe(
        &self,
        generation: &ImmutableGeneration,
        binding: &TenantTableBinding,
        frozen: &FrozenMemtable,
    ) -> Result<crate::scribe::write_recipe::WriteRecipe, ScribeError> {
        let recipe_started = std::time::Instant::now();
        let recipe = crate::scribe::write_recipe::resolve_write_recipe(
            self.operator_pool
                .as_ref()
                .ok_or_else(|| ScribeError::Internal {
                    detail: "writer-v2 staging requires the operator control capability".to_owned(),
                })?,
            self.catalog.as_deref(),
            binding,
            &generation.seal_key,
            &frozen.schema,
        )
        .await?;
        record_persist_stage("resolve_recipe", recipe_started);
        Ok(recipe)
    }

    /// Publishes one target-size generation as its own claim, without a run.
    ///
    /// The claim record is formed before anything is encoded, so a crash at
    /// any later point leaves a floor that keeps recovery from folding a later
    /// generation of the shard past rows only the WAL holds. The generation is
    /// encoded into claim scratch and, once `predecessor` has made the
    /// previous generation of the seal key durable, uploaded and committed
    /// through the same fenced publication a merged claim uses; the claim's
    /// WAL range is folded only after the commit is recorded. Until then the
    /// generation stays pending, its Arrow copy serves its rows, and its WAL
    /// is retained.
    ///
    /// A commit whose response was lost but which reconciled as committed is
    /// complete: the generation is durable and its caller is told so, with a
    /// warning, rather than retrying a publication that already landed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the recipe, record, scratch, encode,
    /// predecessor, transfer buffer, or fenced publication fails. The claim's
    /// record survives a failure, and a retry of the generation re-forms the
    /// same claim, so an uncertain publication is reconciled rather than
    /// published as a new claim.
    pub(super) async fn publish_direct(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        generation: &ImmutableGeneration,
        binding: &TenantTableBinding,
        frozen: &FrozenMemtable,
        predecessor: Option<oneshot::Receiver<()>>,
    ) -> Result<(), ScribeError> {
        let recipe = self.resolve_recipe(generation, binding, frozen).await?;
        let prepared = self
            .persistence_cpu
            .submit(ScribePersistenceCpuOp::PrepareDirectClaim(Box::new(
                crate::scribe::execution_lanes::PrepareDirectClaimOp {
                    frozen: Box::new(frozen.clone()),
                    binding: binding.clone(),
                    recipe,
                    origin: staged_origin(generation)?,
                    memory: self.memory.clone(),
                    staging: Arc::clone(staging),
                },
            )))
            .await;
        let direct = match prepared? {
            ScribePersistenceCpuResult::DirectClaimPrepared(direct) => *direct,
            _ => {
                return Err(ScribeError::Internal {
                    detail: "persistence lane returned the wrong direct claim result".to_owned(),
                });
            }
        };
        if staging.form_direct(&direct).await? {
            return staging.finish_direct(&direct).await;
        }
        let claim = direct.claim();
        #[cfg(any(test, feature = "test-support"))]
        if self.faults.take_object_write(&claim.key().table().name) {
            return Err(ScribeError::Internal {
                detail: "test direct object-store write failure after direct claim prep".to_owned(),
            });
        }
        tracing::debug!(claim = %claim.id(), stage = "encode_direct", "persist stage start");
        let encode_started = std::time::Instant::now();
        let encoded = self
            .persistence_cpu
            .submit(ScribePersistenceCpuOp::EncodeDirect(Box::new(
                crate::scribe::execution_lanes::EncodeDirectOp {
                    frozen: Box::new(frozen.clone()),
                    direct: Box::new(direct.clone()),
                    remote: staging.remote_objects(),
                    memory: self.memory.clone(),
                    staging: Arc::clone(staging),
                },
            )))
            .await;
        let artifacts = match encoded? {
            ScribePersistenceCpuResult::DirectEncoded(artifacts) => *artifacts,
            _ => {
                return Err(ScribeError::Internal {
                    detail: "persistence lane returned the wrong direct encode result".to_owned(),
                });
            }
        };
        record_persist_stage("encode", encode_started);
        let published = async {
            if let Some(predecessor) = predecessor {
                let wait_started = std::time::Instant::now();
                predecessor.await.map_err(|_| ScribeError::Internal {
                    detail: "the previous generation of this seal key failed to stage".to_owned(),
                })?;
                record_persist_stage("predecessor_wait", wait_started);
            }
            staging
                .publish_direct(&direct, &artifacts, self.actor_stream)
                .await
        }
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        self.faults.note_claim_published(&claim.key().table().name);
        self.publish_staging_hint(claim.key());
        if let Some(detail) = published.unacknowledged {
            tracing::warn!(
                operation = "scribe_direct_publication",
                outcome = "reconciled",
                claim = %claim.id(),
                detail = %detail,
                "Scribe direct publication lost its commit response and reconciled as committed"
            );
        }
        Ok(())
    }

    /// Encodes and registers one frozen generation as a durable staged member.
    ///
    /// The encode and fsyncs run at once; the staged record waits for
    /// `predecessor` so a seal key's records publish in generation order.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the previous generation of the seal key
    /// failed (its link dropped unfired), when the staging capability or the
    /// write recipe is unavailable, when the sorted candidate cannot be charged, when the lane returns the wrong result, or when the runs
    /// or their record cannot be made durable.
    pub(super) async fn stage_member(
        &self,
        generation: &Arc<ImmutableGeneration>,
        binding: &TenantTableBinding,
        frozen: &FrozenMemtable,
        predecessor: Option<oneshot::Receiver<()>>,
    ) -> Result<crate::scribe::assembly::StagedMemberId, ScribeError> {
        let staging = self.staging()?;
        let recipe = self.resolve_recipe(generation, binding, frozen).await?;
        tracing::debug!(
            generation_id = generation.generation_id.0,
            stage = "stage_member",
            "persist stage start"
        );
        let staged_started = std::time::Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        self.faults
            .pass_stage_hold(&generation.seal_key.table.name)
            .await;
        #[cfg(any(test, feature = "test-support"))]
        let _encode_guard = self.faults.begin_encode().await;
        let staged = match self
            .persistence_cpu
            .submit(ScribePersistenceCpuOp::StageMember(Box::new(
                crate::scribe::execution_lanes::StageMemberOp {
                    frozen: Box::new(frozen.clone()),
                    binding: binding.clone(),
                    recipe,
                    origin: staged_origin(generation)?,
                    memory: self.memory.clone(),
                    staging: Arc::clone(&staging),
                },
            )))
            .await?
        {
            ScribePersistenceCpuResult::MemberStaged(staged) => *staged,
            ScribePersistenceCpuResult::ClaimAssembled(_)
            | ScribePersistenceCpuResult::DirectClaimPrepared(_)
            | ScribePersistenceCpuResult::DirectEncoded(_)
            | ScribePersistenceCpuResult::ReplayRestored(_) => {
                return Err(ScribeError::Internal {
                    detail: "persistence lane returned the wrong staging result".to_owned(),
                });
            }
        };
        record_persist_stage("stage_member", staged_started);
        record_staged_bytes(&staged);
        let member = staged.member();
        if let Some(predecessor) = predecessor {
            let wait_started = std::time::Instant::now();
            #[cfg(any(test, feature = "test-support"))]
            self.faults
                .note_predecessor_wait(&generation.seal_key.table.name);
            predecessor.await.map_err(|_| ScribeError::Internal {
                detail: "the previous generation of this seal key failed to stage".to_owned(),
            })?;
            record_persist_stage("predecessor_wait", wait_started);
        }
        #[cfg(any(test, feature = "test-support"))]
        if self
            .faults
            .take_stage_register(&generation.seal_key.table.name)
        {
            return Err(ScribeError::Internal {
                detail: "test stage registration failure after member encode".to_owned(),
            });
        }
        let register_started = std::time::Instant::now();
        staging.register_member(staged).await?;
        record_persist_stage("register_member", register_started);
        Ok(member)
    }

    /// Publishes every claim that target or dwell has made due.
    ///
    /// Runs from [`PersistenceRuntime::publish_due`] on the server's lifecycle
    /// tick, so a key that reached target publishes within one tick and a key
    /// whose writes stopped still publishes once its dwell expires. Claims an
    /// earlier publication was refused on are retried first (see
    /// [`Self::publish_claims`]), so each tick retries them. Due claims publish
    /// together, up to the claim budget. Concurrent callers are safe: each
    /// claim is driven by exactly one caller at a time.
    ///
    /// A full claim budget ends the pass without error: the tick yields to the
    /// publications holding the slots and takes the remaining due claims on a
    /// later tick.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a due claim cannot be gathered, admitted,
    /// merged, or published. The claim stays outstanding and its members stay
    /// durable, so the next tick retries it rather than losing rows.
    pub(super) async fn publish_due_claims(&self) -> Result<usize, ScribeError> {
        let staging = self.staging()?;
        let published = self
            .publish_claims(&staging, ClaimSlotWait::Yield, || {
                staging.take_claim(chrono::Utc::now())
            })
            .await?;
        staging.flush_pending_direct_usage().await?;
        Ok(published)
    }

    /// Publishes every retryable claim and every claim `next` hands out, up to
    /// the claim budget at once.
    ///
    /// Claims are independent — each has its own key, members, scratch and
    /// fenced transaction — so they merge, upload and commit together instead
    /// of each waiting for the one before it. Each pass first resumes every
    /// outstanding claim an earlier publication was refused on (see
    /// [`Self::resume_claim`]), then asks `next` for new claims while fewer
    /// than `claim_budget` are in flight; a pass runs again after each claim
    /// settles, so work that becomes due meanwhile is picked up. Publication
    /// ends when there is nothing to take and nothing is in flight. Returns
    /// the number of claims settled.
    ///
    /// A full claim budget is backpressure, not a failure. This publisher
    /// stops taking claims and lets its own in-flight claims settle; when it
    /// has none, `slots` decides whether it ends the pass
    /// ([`ClaimSlotWait::Yield`]) or waits for another publisher's claim to
    /// end its drive ([`ClaimSlotWait::Await`]). An awaiting publisher also
    /// waits, with nothing left to take, until no other publisher in this
    /// process drives a claim, so no member staged before it ends is still
    /// being published when it returns.
    ///
    /// # Errors
    ///
    /// Returns the first error from `next`, from reading retryable claims, or
    /// from a claim's publication. No further claim is taken after it, but
    /// claims already in flight run to their own settlement, so none is
    /// abandoned between its fenced commit and its retirement. A failed claim
    /// stays outstanding with durable members and retries. A waiting
    /// publisher fails when the budget is exhausted and no publisher in this
    /// process drives a claim, because no slot can then be released.
    ///
    /// # Cancellation
    ///
    /// Dropping the future drops every in-flight publication and releases its
    /// drive; each converges on retry like a single interrupted claim, and the
    /// WAL stays authoritative for its rows.
    pub(super) async fn publish_claims(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        slots: ClaimSlotWait,
        mut next: impl FnMut() -> Result<Option<DrivenClaim>, ClaimTakeError>,
    ) -> Result<usize, ScribeError> {
        use futures_util::FutureExt as _;
        use futures_util::StreamExt as _;
        // A fresh claim was just taken from ready members, so only a retried
        // one can have committed already.
        let drive = |claim: DrivenClaim, retried: bool| async move {
            if retried {
                self.resume_claim(staging, &claim).await
            } else {
                self.publish_claim(staging, &claim).await
            }
        };
        let mut in_flight = futures_util::stream::FuturesUnordered::new();
        let mut published = 0_usize;
        let mut failure = None;
        let mut retried_once = false;
        let mut take_failed = false;
        loop {
            // Registered before any claim is asked for, so a drive that ends
            // while this pass runs still wakes a waiting publisher.
            let mut released = std::pin::pin!(staging.claim_released());
            let mut exhausted = None;
            if !retried_once {
                retried_once = true;
                match staging.retryable_claims() {
                    Ok(claims) => {
                        in_flight.extend(claims.into_iter().map(|claim| drive(claim, true)));
                    }
                    Err(error) => {
                        failure.get_or_insert(error);
                        take_failed = true;
                    }
                }
            }
            while !take_failed && exhausted.is_none() && in_flight.len() < self.claim_budget {
                match next() {
                    Ok(Some(claim)) => in_flight.push(drive(claim, false)),
                    Ok(None) => break,
                    Err(ClaimTakeError::BudgetExhausted { budget }) => exhausted = Some(budget),
                    Err(ClaimTakeError::Failed(error)) => {
                        failure.get_or_insert(error);
                        take_failed = true;
                    }
                }
            }
            if in_flight.is_empty() {
                let (ClaimSlotWait::Await, None) = (slots, &failure) else {
                    break;
                };
                // A claim another publisher drives holds members this pass
                // must settle, whether or not it also holds the last slot.
                if !staging.drives_no_claims() {
                    #[cfg(any(test, feature = "test-support"))]
                    self.faults.note_claim_slot_wait();
                    released.await;
                    continue;
                }
                let Some(budget) = exhausted else {
                    break;
                };
                if released.as_mut().now_or_never().is_none() {
                    failure = Some(ClaimTakeError::BudgetExhausted { budget }.into());
                    break;
                }
                continue;
            }
            match in_flight.next().await {
                Some(Ok(())) => published += 1,
                Some(Err(error)) => {
                    failure.get_or_insert(error);
                }
                None => break,
            }
        }
        failure.map_or(Ok(published), Err)
    }

    /// Publishes every staged member that target and dwell would still hold.
    ///
    /// This is the explicit flush: it sweeps every ready key as residue rather
    /// than waiting for target or dwell. Shutdown does not call it; staged
    /// members survive a restart. Publication is still the same fenced
    /// transaction, so a member that cannot publish stays durable and staged
    /// rather than being dropped.
    ///
    /// Returns the number of claims published.
    ///
    /// An outstanding claim whose publication was refused is resumed before
    /// the ready sweep, because settlement is what returns members to the
    /// budget and a refused claim never settled. While another publisher in
    /// this process drives a claim, including one holding every claim slot,
    /// the flush waits for it to settle rather than returning or failing.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the staging capability is absent, when the
    /// assembler refuses a residue claim, when every claim slot is held by a
    /// claim no publisher can run again, or when a claim fails to publish. The
    /// remaining keys stay staged and the WAL stays authoritative for them.
    pub(super) async fn publish_residue(
        &self,
        cause: crate::scribe::assembly::ClaimCause,
    ) -> Result<usize, ScribeError> {
        let staging = self.staging()?;
        // A claim whose publication was refused keeps its slot and its members;
        // nothing returns it to the ready index, so the sweep below cannot see
        // it. `publish_claims` drives those claims first, under their original
        // identity, and the sweep's claims then publish together with them, up
        // to the claim budget.
        let mut keys = staging.ready_keys()?.into_iter();
        let mut key = keys.next();
        let published = self
            .publish_claims(&staging, ClaimSlotWait::Await, || {
                while let Some(current) = &key {
                    if let Some(claim) = staging.take_residue(current, cause)? {
                        return Ok(Some(claim));
                    }
                    key = keys.next();
                }
                Ok(None)
            })
            .await?;
        staging.flush_pending_direct_usage().await?;
        Ok(published)
    }

    /// Publishes only the residue of the assembly keys owning one partition.
    ///
    /// Publication is otherwise pod-wide: every ready key settles together, so
    /// no caller can observe a pod in which one partition is served by a hot
    /// object while a neighbouring partition is still served by its live
    /// authority. That mixed state is a real production state — a claim becomes
    /// due when its own dwell or target says so, not when the pod is quiescent
    /// — and it is the state in which a cut must distinguish what it actually
    /// owns from what merely falls inside its bounds.
    ///
    /// This selects an already-existing ready key and drives the same residue
    /// claim and fenced publication owner `publish_residue` uses. It fabricates
    /// no member, object, row, or cut.
    ///
    /// Returns the number of claims published.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the staging capability is absent, when the
    /// assembler refuses a residue claim, or when a claim fails to publish. The
    /// remaining keys stay staged and the WAL stays authoritative for them.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn publish_partition_residue(
        &self,
        partition: crate::catalog::layout::TimePartition,
    ) -> Result<usize, ScribeError> {
        let staging = self.staging()?;
        let mut published = 0;
        for key in staging.ready_keys()? {
            if key.partition().time() != partition {
                continue;
            }
            while let Some(claim) =
                staging.take_residue(&key, crate::scribe::assembly::ClaimCause::Drain)?
            {
                self.publish_claim(&staging, &claim).await?;
                published += 1;
            }
        }
        Ok(published)
    }

    /// Resumes one claim whose earlier publication was refused.
    ///
    /// A refusal after the fenced commit leaves only retirement to do, so the
    /// claim is first offered to
    /// [`ScribeStagingRuntime::finish_committed`](crate::scribe::staging_runtime::ScribeStagingRuntime::finish_committed);
    /// a claim it finishes is reported exactly like one this worker published
    /// — the Forge wake-up is sent and its slot is free — without merging or
    /// committing again. Every other claim publishes again under its own
    /// identity through [`Self::publish_claim`].
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the committed claim cannot be retired or
    /// settled, or for any refusal [`Self::publish_claim`] reports. The claim
    /// stays outstanding and the next tick resumes it again.
    pub(super) async fn resume_claim(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        claim: &DrivenClaim,
    ) -> Result<(), ScribeError> {
        if !staging.finish_committed(claim).await? {
            return self.publish_claim(staging, claim).await;
        }
        tracing::info!(
            operation = "scribe_claim_publication",
            outcome = "retired_after_commit",
            claim = %claim.id(),
            tenant = %claim.key().tenant(),
            table = %claim.key().table(),
            members = claim.members().len(),
            "Scribe finished retiring a claim whose publication had already committed"
        );
        #[cfg(any(test, feature = "test-support"))]
        self.faults.note_claim_published(&claim.key().table().name);
        self.publish_staging_hint(claim.key());
        Ok(())
    }

    /// Merges and publishes exactly one outstanding claim.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the claim's runs no longer match their
    /// records, when a merged batch or upload part buffers cannot be charged to
    /// the shared root, when an object upload fails, when the lane returns the
    /// wrong result, or when the fenced publication is refused or uncertain.
    pub(super) async fn publish_claim(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        claim: &DrivenClaim,
    ) -> Result<(), ScribeError> {
        let runs = staging.gather(claim).await?;
        #[cfg(any(test, feature = "test-support"))]
        self.faults.pass_object_write_hold().await;
        #[cfg(any(test, feature = "test-support"))]
        let _object_write_guard = self.faults.begin_object_write().await;
        let assembled = self.assemble_claim_output(staging, claim, &runs).await?;
        let published = staging
            .publish(claim, &runs, &assembled, self.actor_stream)
            .await;
        if let Err(error) = &published {
            tracing::warn!(
                operation = "scribe_claim_publication",
                outcome = "refused",
                claim = %claim.id(),
                tenant = %claim.key().tenant(),
                table = %claim.key().table(),
                members = claim.members().len(),
                error = %error,
                "Scribe claim publication was refused; its members stay staged"
            );
        }
        let published = published?;
        #[cfg(any(test, feature = "test-support"))]
        self.faults.note_claim_published(&claim.key().table().name);
        self.publish_staging_hint(claim.key());
        if let Some(detail) = published.unacknowledged {
            let error = ScribeError::Internal { detail };
            // The publication committed and every member retired; the response
            // to it did not survive. Failing here keeps the flush honest about
            // what its caller knows without leaving the pod holding a claim
            // whose rows a durable object already serves.
            return Err(error);
        }
        Ok(())
    }

    /// Merges one claim's gathered runs into objects streamed to object storage.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a test fault seam is armed, when
    /// the persistence lane rejects the assembly, or when the lane returns a
    /// result that does not belong to claim assembly.
    pub(super) async fn assemble_claim_output(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        claim: &StagingClaim,
        runs: &ClaimRuns,
    ) -> Result<AssembledClaim, ScribeError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.fail_before_sql_commit() {
            return Err(ScribeError::Internal {
                detail: "test SQL failure before the first COMMIT attempt".to_owned(),
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        if self.faults.take_object_write(&claim.key().table().name) {
            return Err(ScribeError::Internal {
                detail: "test object-store write failure".to_owned(),
            });
        }
        tracing::debug!(claim = %claim.id(), stage = "assemble_claim", "persist stage start");
        let assemble_started = std::time::Instant::now();
        let assembled = match self
            .assembly_cpu
            .submit(ScribePersistenceCpuOp::AssembleClaim(Box::new(
                crate::scribe::execution_lanes::AssembleClaimOp {
                    claim: Box::new(claim.clone()),
                    runs: Box::new(runs.clone()),
                    remote: staging.remote_objects(),
                    memory: self.memory.clone(),
                    staging: Arc::clone(staging),
                },
            )))
            .await?
        {
            ScribePersistenceCpuResult::ClaimAssembled(assembled) => *assembled,
            ScribePersistenceCpuResult::MemberStaged(_)
            | ScribePersistenceCpuResult::DirectClaimPrepared(_)
            | ScribePersistenceCpuResult::DirectEncoded(_)
            | ScribePersistenceCpuResult::ReplayRestored(_) => {
                return Err(ScribeError::Internal {
                    detail: "persistence lane returned the wrong assembly result".to_owned(),
                });
            }
        };
        record_persist_stage("assemble_claim", assemble_started);
        Ok(assembled)
    }

    /// Returns this worker's staged lifecycle owner.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the pod was provisioned without a
    /// staging volume or without the operator capability publication requires.
    /// Refusing is the conservative outcome: the WAL stays authoritative.
    pub(super) fn staging(&self) -> Result<Arc<ScribeStagingRuntime>, ScribeError> {
        self.staging.clone().ok_or_else(|| ScribeError::Internal {
            detail: "Scribe staging requires a staging volume and the operator capability"
                .to_owned(),
        })
    }

    /// Publishes the best-effort local wake-up after the durable SQL commit.
    pub(super) fn publish_staging_hint(&self, key: &crate::scribe::assembly::ScribeAssemblyKey) {
        let Some(publisher) = &self.staging_file_publisher else {
            return;
        };
        let Ok(binding) = TenantTableBinding::resolve((key.tenant(), key.table().clone())) else {
            return;
        };
        let event = crate::maintenance::StagingFileCommitted::new(binding, key.partition().time());
        let _ = publisher.try_publish(event);
    }
}

/// Terminalizes one automatic visibility span from persistence and shard outcomes.
///
/// This narrow deterministic join keeps the production worker's outcome mapping
/// directly testable without reproducing persistence or shard state machines.
/// Success requires both durable persistence, mailbox delivery, and a successful
/// shard acknowledgment. A dropped acknowledgment is cancellation because the
/// shard outcome is unknown.
pub(super) async fn finish_visibility_publication(
    mut visibility: VisibilityPublishGuard,
    publication_succeeded: bool,
    completion_delivered: bool,
    visibility_result: oneshot::Receiver<Result<(), String>>,
) {
    if !publication_succeeded || !completion_delivered {
        visibility.fail();
        return;
    }
    match visibility_result.await {
        Ok(Ok(())) => visibility.succeed(),
        Ok(Err(_)) => visibility.fail(),
        Err(_) => visibility.cancel(),
    }
}
