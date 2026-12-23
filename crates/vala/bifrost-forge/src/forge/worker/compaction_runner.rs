use super::{
    CancellationToken, Forge, ForgeAttemptState, ForgeCommittedPublication, ForgeDispatchResult,
    ForgeError, ForgeGroupKey, ForgeIcebergRewritePhase, ForgeLease, ForgeRewriteAttempt,
    ForgeTaskClaim, ForgeUnknownAcceptance, ForgeWorker, RewritePublication, Table,
    TenantTableBinding, rewrite_operation, rewrite_volume,
};
#[cfg(feature = "test-support")]
use super::{ForgeRewriteEvidenceRecord, ForgeWorkerCompletionObserver};
use crate::forge::{Arc, Uuid};

/// One admitted plan's complete execution and publication owner.
///
/// The queue owns one of these per plan; popping moves it into the future
/// scheduled on the compaction executor, and consuming it is the whole of that
/// plan's work. It therefore owns exactly what one plan needs and nothing the
/// worker keeps: no queue, no readiness, no worker configuration, no runtime,
/// no heartbeat, no task settlement, and no recovery or maintenance state. That
/// boundary is what lets the worker stay retained for supervision while its
/// plans run without any of them being able to reach it.
pub(crate) struct ForgeCompactionPlanRunner {
    /// Durable task this plan belongs to; the first half of its queue key.
    pub(super) task_id: Uuid,
    /// Planner ordinal of this plan; the second half of its queue key.
    pub(super) plan_index: usize,
    /// The real plan this runner executes, taken exactly once by
    /// [`Self::compact`].
    pub(super) plan: Option<crate::forge::managed::ForgePlannedRewrite>,
    /// Operation identity minted before admission and used by this plan alone.
    ///
    /// A durable operation's Prepared detail is immutable and names exactly the
    /// inputs and outputs one commit replaces. Sibling plans of the same
    /// attempt replace different inputs, so one shared operation could only
    /// describe one of them truthfully.
    pub(super) operation_id: Uuid,
    /// Shared Forge dependency graph this plan publishes through.
    pub(super) forge: Arc<Forge>,
    /// Stable identity of the worker that admitted this plan.
    pub(super) owner: Uuid,
    /// Durable claim this plan publishes under.
    pub(super) claim: ForgeTaskClaim,
    /// Tenant-scoped table this plan publishes to.
    pub(super) binding: TenantTableBinding,
    /// This attempt's table fence, cloned per plan.
    pub(super) lease: ForgeLease,
    /// Managed context, table, evidence, and publication budget the attempt
    /// shares with every one of its plans.
    pub(super) shared: Arc<ForgeRewriteAttempt>,
    /// The attempt's cancellation seam; this plan drains when it is cancelled.
    pub(super) stop: CancellationToken,
    /// Passive test evidence sink; never consulted by a production decision.
    #[cfg(feature = "test-support")]
    pub(super) completion_observer: Option<ForgeWorkerCompletionObserver>,
}

impl std::fmt::Debug for ForgeCompactionPlanRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeCompactionPlanRunner")
            .field("task_id", &self.task_id)
            .field("plan_index", &self.plan_index)
            .field("operation_id", &self.operation_id)
            .finish_non_exhaustive()
    }
}

impl ForgeCompactionPlanRunner {
    /// Builds one plan's runner from its worker and its suspended attempt.
    ///
    /// Everything is captured by value or by `Arc` here, before the plan is
    /// offered, so nothing the runner holds can later be invalidated by the
    /// worker moving on to another claim.
    pub(super) fn new(
        worker: &ForgeWorker,
        state: &ForgeAttemptState,
        plan: crate::forge::managed::ForgePlannedRewrite,
    ) -> Self {
        Self {
            task_id: state.open.claim.task_id,
            plan_index: plan.plan_index,
            plan: Some(plan),
            operation_id: Uuid::now_v7(),
            forge: Arc::clone(&worker.forge),
            owner: worker.owner,
            claim: state.open.claim.clone(),
            binding: state.binding.clone(),
            lease: state.lease.clone(),
            shared: Arc::clone(&state.shared),
            stop: state.fenced.operation_stop.clone(),
            #[cfg(feature = "test-support")]
            completion_observer: worker.completion_observer.clone(),
        }
    }

    /// Rewrites this plan and publishes it under its own operation.
    ///
    /// This is the whole of one plan's work, and it consumes the runner so it
    /// can happen only once. The publication authority, deadline, and retry
    /// budget are the single-plan ones: a sibling's refusal or failure neither
    /// cancels nor weakens it. The attempt identity stays shared, because it is
    /// what every object this attempt wrote is named for and what the
    /// unsettled-output ledger is keyed by.
    ///
    /// # Errors
    ///
    /// Returns whatever managed execution and publication raise for this plan
    /// alone: [`ForgeError::Shutdown`] when the attempt drained,
    /// [`ForgeError::RewriteUnsettled`] when objects exist that no commit
    /// names, [`ForgeError::Catalog`] or [`ForgeError::Reconciliation`] when
    /// the catalog refused or its answer was lost, and the clock, audit,
    /// fence, and object-store failures the boundary raises.
    ///
    /// # Panics
    ///
    /// Panics when the plan was already taken, which consuming `self` prevents.
    pub(super) async fn compact(mut self) -> Result<ForgeDispatchResult, ForgeError> {
        let plan = self
            .plan
            .take()
            .expect("a runner is consumed once and holds its plan until then");
        // A per-plan clone of the attempt's fence: every clone shares one
        // renewal record, so this is a mutable handle onto the same lease
        // rather than a second acquisition.
        let mut lease = self.lease.clone();
        tracing::debug!(
            worker = %self.owner,
            task_id = %self.task_id,
            plan_index = self.plan_index,
            operation_id = %self.operation_id,
            "Forge compaction plan started from the queue"
        );
        let handoff = self
            .shared
            .rewrite
            .rewrite_plan(plan, &self.shared.table, &self.shared.policy)
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    worker = %self.owner,
                    task_id = %self.task_id,
                    plan_index = self.plan_index,
                    operation_id = %self.operation_id,
                    error = %error,
                    "Forge compaction plan rewrite failed"
                );
            })?;
        let metadata = self.shared.table.metadata();
        let context = RewritePublication {
            claim: &self.claim,
            binding: &self.binding,
            identity: crate::forge::publication::RewriteCommitIdentity {
                task_id: self.task_id,
                attempt_id: self.shared.rewrite.attempt_id(),
                operation_id: self.operation_id,
                group: ForgeGroupKey::table_audit_resource(
                    self.binding.tenant,
                    &self.binding.table_ref,
                ),
                plan_hash: crate::forge::planner::plan_hash(&self.claim.plan)?,
                evidence: self.shared.evidence.clone(),
                table_version: self.shared.policy.table_version,
            },
            key: ForgeGroupKey {
                tenant: self.binding.tenant,
                table_ref: self.binding.table_ref.clone(),
                partition: crate::forge::publication::rewrite_group_partition(
                    metadata.default_partition_spec(),
                    handoff.output_data_files.iter(),
                )?,
            },
            partition_spec_id: metadata.default_partition_spec_id(),
            target_file_size_bytes: self.shared.policy.target_file_size_bytes,
            planned_schema_id: metadata.current_schema_id(),
            deadline: self.shared.deadline,
        };
        #[cfg(feature = "test-support")]
        self.record_rewrite_evidence_for_test(&context.identity);
        let outcome = self
            .publish_rewrite(&context, &handoff, &mut lease, &self.stop)
            .await;
        if let Err(error) = &outcome {
            tracing::warn!(
                worker = %self.owner,
                task_id = %self.task_id,
                plan_index = self.plan_index,
                operation_id = %self.operation_id,
                error = %error,
                "Forge compaction plan failed"
            );
        }
        outcome
    }

    /// Records this plan's immutable evidence for a passive test observer.
    ///
    /// Called once managed execution has produced the attempt's evidence and
    /// before publication consumes it, which is the only point where the
    /// evidence and all three durable identities are known together.
    /// Test-support only and side-effect free.
    #[cfg(feature = "test-support")]
    pub(super) fn record_rewrite_evidence_for_test(
        &self,
        identity: &crate::forge::publication::RewriteCommitIdentity,
    ) {
        if let Some(observer) = &self.completion_observer {
            observer.record_rewrite_evidence_for_test(ForgeRewriteEvidenceRecord {
                task_id: identity.task_id,
                attempt_id: identity.attempt_id,
                operation_id: identity.operation_id,
                evidence: identity.evidence.clone(),
            });
        }
    }

    /// Apply the observer's one-shot passive post-handoff barrier.
    ///
    /// Called by publication after managed execution produced the handoff and
    /// before authoritative metadata is reacquired. Without an armed observer
    /// it is a no-op, so no production decision depends on it.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_handoff_for_test(&self) {
        if let Some(observer) = &self.completion_observer {
            observer.pause_after_handoff_for_test().await;
        }
    }

    /// Derives, prepares, and commits one handoff, retrying at most once.
    ///
    /// The first thing this does is load the table again. Managed
    /// execution ran while the table stayed open to every other writer, so the
    /// `Table` this attempt planned against is evidence of what was intended
    /// and never authority to publish: a branch move, a policy change, a
    /// replaced input, or a new delete that arrived during execution must be
    /// observed *before* the Prepared audit and before any catalog mutation, or
    /// a refusal would arrive after the effects it was supposed to prevent.
    /// The claimed base is then resolved out of that fresh metadata by exact
    /// snapshot identity, so a moved head cannot be silently reinterpreted as
    /// the plan's base.
    ///
    /// Each pass re-derives the replacement from the base it is about to commit
    /// against, because replaying a request derived against a stale base is
    /// what would delete files a concurrent writer has already replaced. The
    /// Prepared audit is written exactly once, only behind a complete
    /// `Proceed`, naming the inputs and outputs a successor must reconcile.
    ///
    /// A refusal reached before any catalog call is definite non-acceptance: it
    /// makes no `update_table` call, closes an already-Prepared operation once
    /// as Reset rather than stranding it, and carries the objects the managed
    /// core produced out with it as unsettled evidence so nothing is left that
    /// no attempt can name.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::RewriteUnsettled`] wrapping the refusal when
    /// authority is refused or no call was submitted, [`ForgeError::Catalog`]
    /// or [`ForgeError::Reconciliation`] when the catalog refused or its answer
    /// was lost, and the reload, derivation, audit, fence, and clock failures
    /// the boundary raises.
    /// Reacquires authoritative metadata and refuses before any effect.
    ///
    /// Managed execution ran while the table stayed open to every other
    /// writer, so the `Table` this attempt planned against is evidence of what
    /// was intended and never authority to publish. A branch move, a policy
    /// change, a replaced input, or a new delete that arrived during execution
    /// must be observed here — before one manifest is read for the derivation,
    /// before the Prepared audit, and before any catalog mutation — or a
    /// refusal would arrive after the effects it was supposed to prevent.
    ///
    /// A refusal reached here is definite non-acceptance: no `update_table`
    /// call was made, so the operation closes rather than stranding a successor
    /// with a commit that never happened, and the objects the managed core
    /// produced leave with it as unsettled evidence.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when the reload fails, and
    /// [`ForgeError::RewriteUnsettled`] wrapping the refusal when authority is
    /// refused, alongside the audit, fence, and clock failures that boundary
    /// raises.
    pub(super) async fn acquire_publication_authority(
        &self,
        context: &RewritePublication<'_>,
        handoff: &crate::forge::managed::RewriteHandoff,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<Table, ForgeError> {
        #[cfg(feature = "test-support")]
        self.pause_after_handoff_for_test().await;
        let current = self
            .forge
            .core
            .catalog
            .load_table(&context.binding.table_ident())
            .await
            .map_err(ForgeError::Catalog)?;
        if let Some(refusal) = self
            .rewrite_publication_refusal(context, &current, handoff, lease, stop)
            .await?
        {
            return Err(self
                .abandon_unsubmitted_rewrite(
                    context,
                    None,
                    handoff,
                    ForgeError::Reconciliation {
                        detail: format!(
                            "Forge rewrite publication refused before commit: {refusal:?}"
                        ),
                    },
                    lease,
                )
                .await);
        }
        Ok(current)
    }

    /// Derives one pass's replacement and records the Prepared audit once.
    ///
    /// Each pass re-derives the replacement from the base it is about to commit
    /// against, because replaying a request derived against a stale base is
    /// what would delete files a concurrent writer has already replaced. The
    /// claimed base is resolved out of `current` by exact snapshot identity, so
    /// a moved head cannot be silently reinterpreted as the plan's base.
    ///
    /// The file-level authorities live in the derivation, so a derivation
    /// refusal is a publication refusal and settles like one: no catalog call
    /// was made, and the managed outputs leave as unsettled evidence. The
    /// Prepared audit is written exactly once — when `prepared` is `None` —
    /// naming the inputs and outputs a successor must reconcile.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::RewriteUnsettled`] wrapping the derivation refusal
    /// when the fresh base cannot produce this replacement, and the audit and
    /// SQL failures the Prepared transition raises.
    pub(super) async fn prepare_rewrite_request(
        &self,
        context: &RewritePublication<'_>,
        handoff: &crate::forge::managed::RewriteHandoff,
        current: &Table,
        prepared: Option<&crate::forge::publication::RewriteCommitRequest>,
        lease: &mut ForgeLease,
    ) -> Result<crate::forge::publication::RewriteCommitRequest, ForgeError> {
        let derived = async {
            let base = self
                .forge
                .rewrite_base_at(current, context.claim.base_snapshot_id)
                .await?;
            crate::forge::publication::RewriteCommitRequest::derive(
                crate::forge::publication::RewriteCommitInputs {
                    handoff,
                    base: &base,
                    selected_inputs: &context.claim.plan.inputs,
                    identity: &context.identity,
                },
            )
        }
        .await;
        let request = match derived {
            Ok(request) => request,
            Err(error) => {
                return Err(self
                    .abandon_unsubmitted_rewrite(context, prepared, handoff, error, lease)
                    .await);
            }
        };
        if prepared.is_none() {
            self.forge
                .append_live_transition(
                    lease,
                    &context.key,
                    &rewrite_operation(ForgeIcebergRewritePhase::Prepared),
                    context.audit(ForgeIcebergRewritePhase::Prepared, None, &request)?,
                )
                .await?;
        }
        Ok(request)
    }

    /// Publishes one immutable managed handoff and settles its operation.
    ///
    /// This is the sole boundary between managed execution and the catalog. It
    /// receives outputs that already exist in object storage and nothing that
    /// references them, and it leaves behind either a live replacement whose
    /// operation is settled, or a refusal whose operation is settled, or —
    /// exactly once, for one honest reason — an open Prepared operation a
    /// successor must reconcile from retained evidence.
    ///
    /// The order is load-decide-prepare-commit-settle, and each step exists
    /// because the table stayed open to every other writer while managed
    /// execution ran:
    ///
    /// 1. [`Self::acquire_publication_authority`] reloads the table *after* the
    ///    handoff and decides every knowable authority — lease and fence,
    ///    cancellation, the absolute deadline, branch, base, ancestry, and the
    ///    planned schema/spec/sort policy — against that fresh metadata. The
    ///    pre-execution table is evidence, never authority, so a refusal here
    ///    arrives before any Prepared row and before any catalog mutation.
    /// 2. [`Self::prepare_rewrite_request`] re-derives the replacement against
    ///    the base it is about to commit against, which is what carries the
    ///    file-level authorities (selected inputs still live, delete scope), and
    ///    writes the Prepared audit exactly once — on the first pass only —
    ///    naming the inputs and outputs a successor would reconcile.
    /// 3. The commit is submitted under `context.deadline`, one absolute budget
    ///    shared by every pass. A definite conflict — the catalog *answered*,
    ///    so nothing landed — buys a revalidated retry against the reloaded
    ///    table: the fixed schedule permits three of them, delayed 1s, 2s and
    ///    4s, and each one only while that same deadline still has budget for
    ///    the delay plus a call. No retry renews the deadline, and the schedule
    ///    is deliberately not configurable. Sibling plans of the same attempt
    ///    publish concurrently and independently while this one retries.
    /// 4. A committed submission settles the operation terminally through
    ///    [`Self::settle_committed_rewrite`], which writes the SQL settlement
    ///    and the terminal audit in the same transition.
    ///
    /// The distinction the return value carries is the point of the whole
    /// method. *Definitely unsubmitted* — a refusal, a not-submitted transport
    /// failure, or a definite conflict with the schedule spent — closes the
    /// operation here as Reset, because asking a successor to reconcile a
    /// commit that never started would block that table's fresh work forever.
    /// *Submitted but acceptance unknown* claims nothing: the operation is left
    /// Prepared and the error propagates, so the successor that takes the table
    /// over settles it as Recovered or Reset from the catalog's own snapshots.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when the post-handoff metadata load
    /// fails; [`ForgeError::Reconciliation`] wrapping the refusal when
    /// [`Self::rewrite_publication_refusal`] denies authority;
    /// [`ForgeError::RewriteUnsettled`] when the fresh base cannot re-derive
    /// the replacement or when a definite non-acceptance closes the operation,
    /// carrying the possible outputs as unsettled evidence;
    /// [`ForgeError::Shutdown`] or [`ForgeError::ShutdownRetained`] for a
    /// cancelled attempt, returned bare so the event loop can release the claim;
    /// [`ForgeError::Timeout`] when the absolute deadline expires with a call
    /// in flight; [`ForgeError::Invariant`] when a revalidated retry has no
    /// reloaded table; and the lease, fence, audit, and SQL failures raised by
    /// the authority decision, the Prepared transition, and the terminal
    /// settlement. An audit or settlement failure replaces the originating
    /// reason, because a transition that was not recorded is the more severe
    /// fact.
    ///
    /// # Cancellation and partial progress
    ///
    /// Cancellation observed before submission has zero effect: no Prepared
    /// row, no catalog mutation, and the live cut is exactly as it was.
    /// Cancellation observed while a call is in flight is *not* an answer — the
    /// commit may already have been accepted — so the operation stays Prepared
    /// and the managed outputs stay in object storage, unreferenced, until a
    /// successor settles that operation or the objects are reclaimed as
    /// orphans. Every returned error carries the attempt's possible output
    /// identities for that reason.
    ///
    /// A caller must therefore never read an error as "the catalog rejected the
    /// commit". Only a Reset settlement means that. An error alone means only
    /// that this attempt did not learn of an acceptance.
    pub(super) async fn publish_rewrite(
        &self,
        context: &RewritePublication<'_>,
        handoff: &crate::forge::managed::RewriteHandoff,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let mut current = self
            .acquire_publication_authority(context, handoff, lease, stop)
            .await?;
        // Retains the request each pass derived, which is both the Prepared
        // marker and the exact detail a terminal transition must describe.
        let mut prepared: Option<crate::forge::publication::RewriteCommitRequest> = None;
        let mut retries_spent = 0_u32;
        loop {
            let request = self
                .prepare_rewrite_request(context, handoff, &current, prepared.as_ref(), lease)
                .await?;
            let request: &crate::forge::publication::RewriteCommitRequest =
                prepared.insert(request);
            let (acceptance, conflict) = match self
                .submit_rewrite_commit(context, &current, request, handoff, lease, stop)
                .await?
            {
                Ok(settled) => return Ok(settled),
                Err(outcome) => outcome,
            };
            let conflict = if matches!(
                acceptance,
                crate::forge::publication::RewriteAcceptance::DefiniteConflict
            ) {
                match self
                    .wait_after_definite_conflict(context, retries_spent, conflict, stop)
                    .await?
                {
                    Ok(conflict) => conflict,
                    Err(reason) => {
                        return Err(self
                            .abandon_unsubmitted_rewrite(
                                context,
                                Some(request),
                                handoff,
                                reason,
                                lease,
                            )
                            .await);
                    }
                }
            } else {
                conflict
            };
            let (action, reloaded_after_conflict) = self
                .rewrite_follow_up(
                    context,
                    acceptance,
                    request,
                    handoff,
                    retries_spent,
                    lease,
                    stop,
                )
                .await?;
            match action {
                crate::forge::publication::RewriteConflictAction::ReconcileWithoutRecommit => {
                    return Self::reconcile_without_recommit(context, acceptance, conflict);
                }
                crate::forge::publication::RewriteConflictAction::ResetDefinitelyUncommitted => {
                    // Certain non-acceptance, so this operation is closed here
                    // rather than left open for a successor to reconcile a
                    // commit that never happened. The outputs stay unreferenced
                    // and are reclaimed as orphans.
                    return Err(self
                        .abandon_unsubmitted_rewrite(
                            context,
                            Some(request),
                            handoff,
                            conflict,
                            lease,
                        )
                        .await);
                }
                crate::forge::publication::RewriteConflictAction::RevalidateAndRecommit => {}
            }
            retries_spent = retries_spent.saturating_add(1);
            current = reloaded_after_conflict.ok_or_else(|| ForgeError::Invariant {
                detail: "a revalidated Forge rewrite retry has no reloaded table".to_owned(),
            })?;
        }
    }

    /// Submits one prepared rewrite commit and either settles a terminal
    /// commit/unsubmitted refusal or returns the conflict classification for
    /// retry/reconciliation.
    ///
    /// # Errors
    ///
    /// Returns any lease, settlement, or unsubmitted-abandonment error.
    async fn submit_rewrite_commit(
        &self,
        context: &RewritePublication<'_>,
        current: &Table,
        request: &crate::forge::publication::RewriteCommitRequest,
        handoff: &crate::forge::managed::RewriteHandoff,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<
        Result<ForgeDispatchResult, (crate::forge::publication::RewriteAcceptance, ForgeError)>,
        ForgeError,
    > {
        match self
            .forge
            .commit_rewrite(
                lease,
                crate::forge::publication::ForgeRewriteCommit {
                    table: current,
                    request,
                    deadline: context.deadline,
                },
                stop,
            )
            .await?
        {
            crate::forge::publication::RewriteSubmission::Committed(committed) => self
                .settle_committed_rewrite(context, request, *committed, lease)
                .await
                .map(Ok),
            crate::forge::publication::RewriteSubmission::NotSubmitted(error) => Err(self
                .abandon_unsubmitted_rewrite(context, Some(request), handoff, error, lease)
                .await),
            crate::forge::publication::RewriteSubmission::DefiniteConflict(error) => Ok(Err((
                crate::forge::publication::RewriteAcceptance::DefiniteConflict,
                error,
            ))),
            crate::forge::publication::RewriteSubmission::AcceptanceUnknown(error) => Ok(Err((
                crate::forge::publication::RewriteAcceptance::Ambiguous,
                error,
            ))),
        }
    }

    /// Waits out the conflict backoff before revalidating a definite catalog
    /// conflict.
    ///
    /// Returns `Ok(Ok(conflict))` when retry may proceed or `Ok(Err(reason))`
    /// when backoff stopped retries and the caller must abandon the operation.
    ///
    /// # Errors
    ///
    /// Returns any backoff scheduling error.
    async fn wait_after_definite_conflict(
        &self,
        context: &RewritePublication<'_>,
        retries_spent: u32,
        conflict: ForgeError,
        stop: &CancellationToken,
    ) -> Result<Result<ForgeError, ForgeError>, ForgeError> {
        tracing::debug!(
            task_id = %context.claim.task_id,
            error = %conflict,
            retries_spent,
            "re-deriving one Forge rewrite after a definite catalog conflict"
        );
        if let Some(stopped) = self.conflict_backoff(context, retries_spent, stop).await? {
            let reason = match stopped {
                crate::forge::publication::RewriteRetryStop::Cancelled => ForgeError::Shutdown,
                crate::forge::publication::RewriteRetryStop::Exhausted
                | crate::forge::publication::RewriteRetryStop::DeadlineTruncated => conflict,
            };
            return Ok(Err(reason));
        }
        Ok(Ok(conflict))
    }

    /// Reports one publication that must reconcile rather than commit again.
    ///
    /// Ambiguity is the one non-success this owner may not settle: the
    /// operation is open and its outputs may be live, so the attempt is
    /// released to durable recovery carrying the operation id and the failure
    /// as diagnostics. Every other reconcile-without-recommit outcome is a
    /// definite refusal whose effect was already found on the table, which its
    /// caller settles as the failure it is.
    ///
    /// # Errors
    ///
    /// Returns `conflict` unchanged for a definite refusal.
    pub(super) fn reconcile_without_recommit(
        context: &RewritePublication<'_>,
        acceptance: crate::forge::publication::RewriteAcceptance,
        conflict: ForgeError,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        if matches!(
            acceptance,
            crate::forge::publication::RewriteAcceptance::Ambiguous
        ) {
            return Ok(ForgeDispatchResult::AcceptanceUnknown(Box::new(
                ForgeUnknownAcceptance {
                    operation_id: context.identity.operation_id,
                    error: conflict,
                },
            )));
        }
        Err(conflict)
    }

    /// Waits the definite-conflict backoff owed before the next revalidated
    /// retry.
    ///
    /// The wait belongs before the revalidation, not after it: a plan that
    /// reloaded metadata and then slept would resubmit against a picture of the
    /// table that is already as old as the backoff.
    ///
    /// Returns the stop that ended the wait, or `None` when the retry may
    /// proceed. Every stop is definite non-acceptance, so the caller closes the
    /// operation rather than resubmitting.
    ///
    /// # Errors
    ///
    /// Returns the clock failure the deadline comparison raises.
    pub(super) async fn conflict_backoff(
        &self,
        context: &RewritePublication<'_>,
        retries_spent: u32,
        stop: &CancellationToken,
    ) -> Result<Option<crate::forge::publication::RewriteRetryStop>, ForgeError> {
        Ok(crate::forge::publication::RewriteConflictSchedule::wait(
            retries_spent,
            context.deadline,
            self.forge.core.clock.now()?,
            stop,
        )
        .await
        .err())
    }

    /// Reports the one authority a fresh publication pass fails, if any.
    ///
    /// Split out so the refusal is decided against `current` — metadata loaded
    /// after managed execution — with no derived request in hand yet: an
    /// authority that has already lapsed must refuse before this attempt spends
    /// manifest reads deriving a replacement it may not publish, and long
    /// before the Prepared audit. The file-level dimensions stay with
    /// [`crate::forge::publication::RewriteCommitRequest::derive`], which owns them.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Lease`] or [`ForgeError::Sql`] when the lease
    /// cannot be renewed, the clock failures the deadline comparison raises,
    /// and the catalog failures the current-head live-set read raises.
    pub(super) async fn rewrite_publication_refusal(
        &self,
        context: &RewritePublication<'_>,
        current: &Table,
        handoff: &crate::forge::managed::RewriteHandoff,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<Option<crate::forge::publication::RewriteRefusal>, ForgeError> {
        let authority = self
            .rewrite_authority(
                lease,
                current,
                context,
                context.claim.base_snapshot_id,
                handoff,
                stop,
            )
            .await?;
        Ok(match authority.decide() {
            crate::forge::publication::RewriteCommitDecision::Proceed => None,
            crate::forge::publication::RewriteCommitDecision::Refuse(refusal) => Some(refusal),
        })
    }

    /// Closes one publication that provably made no catalog call.
    ///
    /// Two things have to happen together and neither is optional. An operation
    /// that reached Prepared is settled once as Reset, because leaving it open
    /// would ask a successor to reconcile a commit that never started. And the
    /// objects the managed core already wrote travel out on the returned error
    /// as unsettled evidence, because this attempt is the last thing that can
    /// name them; they stay unreferenced and are reclaimed as orphans.
    ///
    /// Cancellation is the one refusal that is returned bare. The event loop
    /// matches [`ForgeError::Shutdown`] exactly to release a cleanly cancelled
    /// claim, and a wrapper would silently turn that release into a retention.
    ///
    /// Returns the error to propagate, which is the audit failure instead when
    /// the Reset transition could not be recorded.
    pub(super) async fn abandon_unsubmitted_rewrite(
        &self,
        context: &RewritePublication<'_>,
        prepared: Option<&crate::forge::publication::RewriteCommitRequest>,
        handoff: &crate::forge::managed::RewriteHandoff,
        reason: ForgeError,
        lease: &mut ForgeLease,
    ) -> ForgeError {
        if let Some(request) = prepared {
            let reset = match context.audit(ForgeIcebergRewritePhase::Reset, None, request) {
                Ok(detail) => detail,
                Err(error) => return error,
            };
            if let Err(error) = self
                .forge
                .append_live_transition(
                    lease,
                    &context.key,
                    &rewrite_operation(ForgeIcebergRewritePhase::Reset),
                    reset,
                )
                .await
            {
                return error;
            }
        }
        if matches!(
            reason,
            ForgeError::Shutdown
                | ForgeError::ShutdownRetained
                | ForgeError::RewriteUnsettled { .. }
        ) {
            return reason;
        }
        ForgeError::RewriteUnsettled {
            source: Box::new(reason),
            possible_outputs: Self::unsettled_rewrite_outputs(handoff),
        }
    }

    /// Projects one handoff's outputs into the unsettled-object evidence shape.
    ///
    /// The core returned a handoff, so every object it names was written and
    /// closed; `settled` is therefore true and the ordinal is the handoff's own
    /// order, which is the only attempt-global ordering this owner can honestly
    /// report.
    pub(super) fn unsettled_rewrite_outputs(
        handoff: &crate::forge::managed::RewriteHandoff,
    ) -> Vec<crate::forge::managed::ForgeUnsettledOutput> {
        handoff
            .output_data_files
            .iter()
            .zip(0_u64..)
            .map(
                |(file, logical_ordinal)| crate::forge::managed::ForgeUnsettledOutput {
                    logical_ordinal,
                    path: file.file_path().to_owned(),
                    settled: true,
                },
            )
            .collect()
    }

    /// Records the terminal audit for a rewrite the catalog accepted.
    ///
    /// The committed snapshot identity is read off the table the commit
    /// returned rather than predicted, so the audit row names the snapshot a
    /// successor would find if it had to reconcile this operation instead.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the request cannot render its
    /// audit paths, and the fence and SQL failures the audit append raises.
    pub(super) async fn settle_committed_rewrite(
        &self,
        context: &RewritePublication<'_>,
        request: &crate::forge::publication::RewriteCommitRequest,
        committed: Table,
        lease: &mut ForgeLease,
    ) -> Result<ForgeDispatchResult, ForgeError> {
        let committed_snapshot_id = committed
            .metadata()
            .current_snapshot()
            .map(|snapshot| snapshot.snapshot_id());
        self.forge
            .append_live_transition(
                lease,
                &context.key,
                &rewrite_operation(ForgeIcebergRewritePhase::Committed),
                context.audit(
                    ForgeIcebergRewritePhase::Committed,
                    committed_snapshot_id,
                    request,
                )?,
            )
            .await?;
        Ok(ForgeDispatchResult::Committed(Box::new(
            ForgeCommittedPublication {
                table: committed,
                volume: Some(rewrite_volume(request)),
            },
        )))
    }

    /// Decides what one non-success catalog outcome permits next.
    ///
    /// A refusal is only *certain non-acceptance* if this operation's effect is
    /// absent from the table. A lost response looks identical from here — the
    /// replacement landed, the answer did not — and a resubmission would then
    /// delete files the landed snapshot already replaced. Reading the task
    /// identity back off the table separates the two, so an already-landed
    /// rewrite is never reset and never re-committed: the operation stays open
    /// and a successor settles it from that same evidence. Ambiguity is never
    /// given that chance; it reconciles without loading anything, because no
    /// observation made after a lost answer can make resubmitting it safe.
    ///
    /// Returns the action together with the reloaded table a revalidated retry
    /// must derive against, which is `None` for every terminal action.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Reconciliation`] when the refusal arrived after
    /// this task's own effect landed, and the catalog, object-store, clock, and
    /// fence failures the reload and the authority read raise.
    #[expect(
        clippy::too_many_arguments,
        reason = "a follow-up decision needs the whole publication frame: context, acceptance, request, handoff, retry count, fence, and cancellation"
    )]
    pub(super) async fn rewrite_follow_up(
        &self,
        context: &RewritePublication<'_>,
        acceptance: crate::forge::publication::RewriteAcceptance,
        request: &crate::forge::publication::RewriteCommitRequest,
        handoff: &crate::forge::managed::RewriteHandoff,
        retries_spent: u32,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<
        (
            crate::forge::publication::RewriteConflictAction,
            Option<Table>,
        ),
        ForgeError,
    > {
        match acceptance {
            crate::forge::publication::RewriteAcceptance::Ambiguous => Ok((
                acceptance.next_action(
                    retries_spent,
                    false,
                    crate::forge::publication::RewriteCommitDecision::Proceed,
                ),
                None,
            )),
            crate::forge::publication::RewriteAcceptance::DefiniteConflict => {
                let refreshed = self
                    .forge
                    .core
                    .catalog
                    .load_table(&context.binding.table_ident())
                    .await
                    .map_err(ForgeError::Catalog)?;
                if ForgeWorker::find_retained_task_evidence(
                    &self.forge,
                    context.binding,
                    &refreshed,
                    "forge.operation_id",
                    context.identity.operation_id,
                )
                .await?
                .is_some()
                {
                    return Err(ForgeError::Reconciliation {
                        detail: "Forge rewrite commit was refused after its own effect landed"
                            .to_owned(),
                    });
                }
                let authority = self
                    .rewrite_authority(
                        lease,
                        &refreshed,
                        context,
                        request.base_snapshot_id,
                        handoff,
                        stop,
                    )
                    .await?;
                let action = acceptance.next_action(
                    retries_spent,
                    context.deadline.passed(self.forge.core.clock.now()?),
                    authority.decide(),
                );
                Ok((action, Some(refreshed)))
            }
        }
    }

    /// Collects every knowable authority for one publication at the boundary.
    ///
    /// Nothing here decides anything: each field is answered by the owner that
    /// actually knows it — the lease, the clock, the loaded table — and the
    /// ordering and completeness of the verdict belong to
    /// [`crate::forge::publication::RewriteCommitAuthority::decide`]. Reading them all
    /// before any of them is acted on is what keeps a refusal free of partial
    /// effects.
    ///
    /// `inputs_all_live` is answered against the *current head*, not against
    /// the planning base. A retained planning snapshot lets a disjoint plan
    /// compose on a moving head, but it never permits replacing an input a
    /// concurrent writer already removed: doing so would resurrect the rows the
    /// earlier replacement retired. The head's live data set is therefore read
    /// through the same manifest reader publication already owns, and the
    /// authority holds only when every rewritten path is still in it.
    ///
    /// `delete_scope_safe` is recorded as held because
    /// [`crate::forge::publication::RewriteCommitRequest::derive`] is its owner and
    /// refuses otherwise: the caller derives against the planning base right
    /// after this call and settles that refusal the same way, so the two halves
    /// of the decision cover every dimension between them.
    ///
    /// The base is named by the durable claim rather than read off a derived
    /// request, so this can run against freshly loaded metadata.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the lease cannot be renewed against the
    /// operator pool, the clock failures the deadline comparison raises, and
    /// the catalog and manifest failures the current-head live-set read raises.
    pub(super) async fn rewrite_authority(
        &self,
        lease: &mut ForgeLease,
        table: &Table,
        context: &RewritePublication<'_>,
        base_snapshot_id: i64,
        handoff: &crate::forge::managed::RewriteHandoff,
        stop: &CancellationToken,
    ) -> Result<crate::forge::publication::RewriteCommitAuthority, ForgeError> {
        let inputs_all_live = self
            .current_head_holds_inputs(table, &handoff.rewritten_data_files)
            .await?;
        let metadata = table.metadata();
        let selected = self
            .forge
            .retained_definition(
                &context.binding.table_ref.fqn(),
                table,
                context.identity.table_version,
            )
            .await?;
        Ok(crate::forge::publication::RewriteCommitAuthority {
            fence: crate::forge::publication::RewriteFenceAuthority {
                lease_held: lease.renew().await?,
                fence_held: !lease.remaining().is_zero(),
                commit_window_fits: lease
                    .commit_window_fits(self.forge.core.config.commit_window()),
            },
            attempt: crate::forge::publication::RewriteAttemptAuthority {
                cancelled: stop.is_cancelled(),
                deadline_passed: context.deadline.passed(self.forge.core.clock.now()?),
            },
            table: crate::forge::publication::RewriteTableAuthority {
                base_is_retained: metadata.snapshot_by_id(base_snapshot_id).is_some(),
                schema_unchanged: context.planned_schema_id == metadata.current_schema_id()
                    && selected.schema.schema_id() == context.planned_schema_id,
            },
            files: crate::forge::publication::RewriteFileAuthority {
                inputs_all_live,
                delete_scope_safe: true,
            },
        })
    }

    /// Reports whether every rewritten input is still live on the current head.
    ///
    /// The head's own live file set is read through
    /// [`crate::forge::Forge::rewrite_base_at`], the one manifest-reading owner, so
    /// this check never duplicates manifest traversal. A table with no current
    /// snapshot holds nothing, which refuses any plan that names an input.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when the manifest list or a manifest
    /// cannot be read, and the invariant failures the base assembly raises.
    pub(super) async fn current_head_holds_inputs(
        &self,
        table: &Table,
        rewritten_data_files: &[String],
    ) -> Result<bool, ForgeError> {
        if rewritten_data_files.is_empty() {
            return Ok(true);
        }
        let Some(head) = table.metadata().current_snapshot_id() else {
            return Ok(false);
        };
        let live = self.forge.rewrite_base_at(table, head).await?;
        Ok(live.holds_all_data(rewritten_data_files))
    }
}
