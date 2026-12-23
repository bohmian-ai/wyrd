//! Persistence worker executing member staging and claim publication jobs.

use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tracing::Instrument;
use vala_sql::OperatorPool;

use crate::catalog::TenantTableBinding;
use crate::contracts::ScribeError;
use crate::maintenance::StagingFilePublisher;
use crate::resources::ScribeResources;
use crate::scribe::assembly::StagingClaim;
use crate::scribe::claim_assembly::{AssembledClaim, ClaimRuns};
use crate::scribe::execution_lanes::{
    ScribePersistenceCpuOp, ScribePersistenceCpuPool, ScribePersistenceCpuResult,
};
use crate::scribe::memtable::{DurableEvidence, FrozenMemtable};
use crate::scribe::staging_runtime::{ClaimTakeError, DrivenClaim, ScribeStagingRuntime};
use crate::stream_identity::StreamIdentity;

#[cfg(any(test, feature = "test-support"))]
use super::PersistenceFaults;
use super::{
    ImmutableGeneration, PersistenceCompletion, PersistenceJob, PersistenceRuntimeContext,
    StagingOrder, VisibilityPublishGuard, finish_visibility_publication, record_persist_stage,
    record_staged_bytes, send_persistence_completion, staged_origin,
};

/// Sizes the claim-merge lane from the CPUs the persistence lane leaves free.
///
/// Member encoding on the persistence lane and claim merges run at the same
/// time, so giving merges every effective CPU would oversubscribe the pod by
/// the persistence lane's width. The lane keeps at least one thread so claims
/// always progress, and never more than `claim_budget`, since no more merges
/// can be outstanding at once.
pub(super) fn merge_lane_threads(
    effective_cpu: usize,
    persistence_threads: usize,
    claim_budget: usize,
) -> usize {
    effective_cpu
        .saturating_sub(persistence_threads)
        .max(1)
        .min(claim_budget.max(1))
}

/// How a publisher reacts when every claim slot is held and it has no claim
/// of its own in flight.
#[derive(Debug, Clone, Copy)]
enum ClaimSlotWait {
    /// End the pass; a periodic caller takes the remaining work next time.
    Yield,
    /// Wait for every claim another publisher drives to settle or become
    /// retryable before ending.
    Await,
}

/// Owns the dependencies and durable workflow for one persistence worker.
///
/// Workers share the bounded queue but keep all object-store, SQL, WAL, memory,
/// retry-fault, and manifest-ordering state behind this concrete owner. The
/// manifest mutex serializes publication while independent workers may encode
/// and upload different generations.
#[derive(Clone)]
pub(super) struct PersistenceWorker {
    /// Audited operator pool for atomically fenced publication.
    pub(super) operator_pool: Option<OperatorPool>,
    /// Catalog holding the retained revision each member is written under.
    catalog: Option<Arc<crate::catalog::BifrostCatalog>>,
    /// Shared durable failure ledger consumed by startup recovery.
    failures: Arc<Mutex<Vec<String>>>,
    /// Replacement actor identity used only for publication authority.
    actor_stream: StreamIdentity,
    /// Bounded CPU lane used for Parquet encoding.
    persistence_cpu: ScribePersistenceCpuPool,
    /// Dedicated lane that runs claim merges.
    ///
    /// A merge can take tens of seconds; on its own threads it never queues
    /// generation staging, so ingest and shutdown's final flush do not wait on
    /// it. It admits every claim the budget lets publish at once and merges as
    /// many together as the pod has effective CPUs.
    assembly_cpu: ScribePersistenceCpuPool,
    /// Claims this worker publishes at once: the assembler's claim budget, so
    /// every claim slot it hands out has a publication driving it.
    claim_budget: usize,
    /// Scribe memory budget for persistence workspace reservations.
    memory: ScribeResources,
    /// Optional local wake-up publisher used after confirmed file-list commits.
    staging_file_publisher: Option<StagingFilePublisher>,
    /// Test-only fault points for deterministic persistence-path coverage.
    #[cfg(any(test, feature = "test-support"))]
    faults: PersistenceFaults,
    /// Pod-level owner of staged members and their assembly claims.
    ///
    /// `None` only when this pod was provisioned without a staging volume or
    /// without the operator capability publication requires; such a worker
    /// refuses durable work rather than persisting through a second path.
    pub(super) staging: Option<Arc<ScribeStagingRuntime>>,
}

impl PersistenceWorker {
    /// Reports whether the test fault injector refuses the next SQL commit.
    ///
    /// Compiled only for tests and `test-support`; production has no injector.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    fn fail_before_sql_commit(&self) -> bool {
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
    async fn persist_generation(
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
    async fn deliver_completion(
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
    async fn persist_once(
        &self,
        generation: &Arc<ImmutableGeneration>,
        binding: &TenantTableBinding,
        order: StagingOrder,
    ) -> Result<DurableEvidence, ScribeError> {
        let generation_id = generation.generation_id.0;
        let frozen = generation.frozen_snapshot();
        let staging = self.staging()?;
        let evidence = if staging.publishes_directly(&frozen) {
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
    async fn resolve_recipe(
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
    async fn publish_direct(
        &self,
        staging: &Arc<ScribeStagingRuntime>,
        generation: &ImmutableGeneration,
        binding: &TenantTableBinding,
        frozen: &FrozenMemtable,
        predecessor: Option<oneshot::Receiver<()>>,
    ) -> Result<(), ScribeError> {
        let recipe = self.resolve_recipe(generation, binding, frozen).await?;
        let context = crate::scribe::staging_runtime::ClaimContext {
            schema: Arc::clone(&frozen.schema),
            layout: (*recipe.layout).clone(),
            sort_order_id: recipe.sort_order_id,
            binding: binding.clone(),
        };
        let direct = staging.direct_claim(
            &crate::scribe::member_stager::StageMemberRequest {
                frozen,
                binding,
                layout: &recipe.layout,
                origin: staged_origin(generation)?,
                memory: self.memory.clone(),
                ready_at: chrono::Utc::now(),
            },
            context,
        )?;
        if staging.form_direct(&direct).await? {
            return staging.finish_direct(&direct).await;
        }
        let claim = direct.claim();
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
    async fn stage_member(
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
        self.publish_claims(&staging, ClaimSlotWait::Yield, || {
            staging.take_claim(chrono::Utc::now())
        })
        .await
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
    async fn publish_claims(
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
        loop {
            // Registered before any claim is asked for, so a drive that ends
            // while this pass runs still wakes a waiting publisher.
            let mut released = std::pin::pin!(staging.claim_released());
            let mut exhausted = None;
            if failure.is_none() {
                match staging.retryable_claims() {
                    Ok(claims) => {
                        in_flight.extend(claims.into_iter().map(|claim| drive(claim, true)));
                    }
                    Err(error) => failure = Some(error),
                }
            }
            while failure.is_none() && exhausted.is_none() && in_flight.len() < self.claim_budget {
                match next() {
                    Ok(Some(claim)) => in_flight.push(drive(claim, false)),
                    Ok(None) => break,
                    Err(ClaimTakeError::BudgetExhausted { budget }) => exhausted = Some(budget),
                    Err(ClaimTakeError::Failed(error)) => failure = Some(error),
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
        self.publish_claims(&staging, ClaimSlotWait::Await, || {
            while let Some(current) = &key {
                if let Some(claim) = staging.take_residue(current, cause)? {
                    return Ok(Some(claim));
                }
                key = keys.next();
            }
            Ok(None)
        })
        .await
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
    async fn publish_claim(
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
    async fn assemble_claim_output(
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
    fn staging(&self) -> Result<Arc<ScribeStagingRuntime>, ScribeError> {
        self.staging.clone().ok_or_else(|| ScribeError::Internal {
            detail: "Scribe staging requires a staging volume and the operator capability"
                .to_owned(),
        })
    }

    /// Publishes the best-effort local wake-up after the durable SQL commit.
    fn publish_staging_hint(&self, key: &crate::scribe::assembly::ScribeAssemblyKey) {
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
