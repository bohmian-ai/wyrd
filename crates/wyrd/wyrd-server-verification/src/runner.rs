//! The generic Verifier runner: claim, execute, stage, settle.
//!
//! [`VerifierRunner`] is the worker the process engine's
//! [`run_worker`](vala_verify::VerificationEngine::run_worker) drives; it
//! claims and starts executions without execution-count permits. The claim transaction also resolves the execution's target
//! through [`VerifierCardCache::resolve`](super::cache::VerifierCardCache::resolve), the one read route direct verify
//! and acceptance share, on the same connection, so an execution holds a
//! connection only to claim, settle, and renew. Every execution runs through the one
//! building-block engine [`HostedBlocks`] builds, as the authority accepted
//! with it and executed by the tenant SYSTEM principal; a scheduled window
//! first scores its drift requirements through [`DriftEngine`]. Every claim
//! is driven by [`Claim::run`], which owns recovery, the attempt limit,
//! failure classification, parking, delivery and which one transition the
//! claim ends in, while still holding its claim permit and its renewed
//! lease. This runner supplies what it works with: [`HostedClaim`] resumes
//! the history the execution's queue row selects and computes over the input
//! it pins, the process [`ScribeOutbox`] records what it adds, and
//! [`HostedLease`] commits the transition in one transaction fenced by the
//! claim's lease token. While an execution is in
//! flight its lease is renewed by [`LeaseRenewal`]. Claims, renewals, and
//! settlements are engine mechanics, not authorization decisions, so none of
//! them writes audit.

use std::collections::BTreeMap;
#[cfg(any(test, feature = "test-support"))]
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Mutex;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use tokio::sync::Semaphore;
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::watch::Sender;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use tracing::field::Empty;
use vala_verify::{
    Claim, ClaimFacts, ClaimSettlement, ClaimTarget, EngineOutcome, ReadFailure, Requeue, Settled,
    VerificationQueue as _,
};
use vala_verify_eval::{Decisions, DriftChecks, EngineError, HostWork, VerificationGraph};
use vala_verify_history::Source;
use wyrd_runtime::AcceptedAuthority;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{CardPermissionScope, PrincipalId};
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::ids::{ApprovalId, SlotName};
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::VerificationError;
use wyrd_spec::verification::execution::InputDeclaration;
use wyrd_spec::verification::state::RecordedApproval;
use wyrd_spec::verification::{TaskId, VerificationExecutionStatus, VerifierReadiness};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::verification_settlement::Completion;
use wyrd_sql::queries::verifier_executions::{
    ClaimedExecution, EnqueueRefusal, ExecutionOrigin, RetryOutcome, Settlement, TerminalStatus,
    VerifierExecutionQueue,
};
use wyrd_sql::{OperatorPool, SqlError, TenantConn, WyrdPostgres};

#[cfg(any(test, feature = "test-support"))]
use super::CapabilityCrash;
use super::RuntimeLimits;
use super::approvals::ApprovalDecisions;
use super::cache::{Db, Target};
use super::claims::{ClaimLoop, LeasedWork};
use super::drift::DriftEngine;
use super::evidence::{DeferredEvidence, EvidenceSource};
use super::group_commit::{CommitError, GroupCommit};
use super::health::RuntimeCapability;
use super::hosted::blocks::{Execution, HostedBlocks};
use super::inputs::InputResolver;
use super::leases::LeaseRenewal;
use super::state::HostedRunState;
use super::submissions::SubmissionQueue;
use super::telemetry::{ExecutionMode, ExecutionTelemetry, Phase, record_commit};
use crate::domain_state::VerificationState;
use crate::github_delivery::GithubDeliveries;
use wyrd_server_auth::Caller;
use wyrd_server_auth::{SystemReadAuthority, SystemReadAuthorityError};
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_github::extraction::PullRequestSource;
use wyrd_server_outbox::{GatewayCallContext, ScribeOutbox};

mod claim;
mod publication;
mod retirement;

use claim::HostedClaim;
pub(crate) use publication::{committed, lifecycle_write};

/// Stable error code when the exact Verifier Card cannot be loaded or is not
/// a Verifier.
pub const VERIFIER_UNAVAILABLE: &str = "verifier_unavailable";
/// One claimed execution, its resolved Verifier, and the attempt span opened
/// before its claim.
///
/// The `verification.attempt` span is created before the claim statement
/// runs and closes when the attempt settles, so one trace covers claim,
/// Verifier resolution, evidence read, engine execution, result staging, and
/// settlement. It carries only scrubbed identifiers and
/// bounded labels.
pub struct AttemptClaim {
    /// The claimed execution.
    run: ClaimedExecution,
    /// The exact Verifier, or why the run cannot run.
    verifier: Result<Arc<Target>, Refused>,
    /// When the claim transaction started and finished resolving the
    /// Verifier, recorded as the attempt's `load` phase. The start anchors
    /// the claimed remaining deadline, so loading and handoff spend it.
    loaded: (Instant, Instant),
    /// The attempt's root span.
    span: tracing::Span,
}

impl AttemptClaim {
    /// When the run was admitted, on this process's clock: its age before
    /// the claim transaction began, so never later than it was.
    fn admitted(&self) -> Instant {
        let claimed = self.loaded.0;
        claimed.checked_sub(self.run.age).unwrap_or(claimed)
    }
}

/// A claimed execution whose target cannot run.
pub struct Refused {
    /// The error the execution ends with.
    error: VerificationError,
    /// The tenant SYSTEM principal its decision is recorded as, when active.
    system: Option<PrincipalId>,
}

/// A claim's graph restored from its state, and the evidence it runs over.
type Restored = (
    VerificationGraph<HostedRunState>,
    BTreeMap<SlotName, InputDeclaration>,
);

/// One claimed execution's lease, whose token fences its settlement.
pub(crate) struct HostedLease {
    /// The runner whose queue and group commit settle it.
    runner: Arc<VerifierRunner>,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The claimed execution, shared with the claim that reads it while this
    /// lease settles.
    run: Arc<ClaimedExecution>,
    /// When the run was admitted; see [`AttemptClaim::admitted`].
    admitted: Instant,
    /// The attempt's root span, which records the error it settles with.
    attempt: tracing::Span,
    /// Set when the claim first offers its settlement.
    settling: Option<Settling>,
}

/// One claim's settlement, from its first offer.
struct Settling {
    /// When it was first offered.
    started: Instant,
    /// The span every offer runs in.
    span: tracing::Span,
    /// Whether admission backpressure deferred the claim.
    refused: bool,
}

impl HostedLease {
    /// Commit `settlement` through [`VerifierRunner::settle`], opening the
    /// claim's one settlement span on its first offer.
    ///
    /// # Errors
    /// As [`VerifierRunner::settle`].
    ///
    /// # Panics
    /// As [`VerifierRunner::settle`].
    pub(crate) async fn settle(
        &mut self,
        settlement: &ClaimSettlement<Completion>,
    ) -> Result<Settled, CommitError> {
        let settling = self.settling.get_or_insert_with(|| {
            if let ClaimSettlement::Terminate(_, error)
            | ClaimSettlement::Requeue(Requeue::Retry(error) | Requeue::Defer(error)) =
                settlement
            {
                self.attempt.record("error_code", error.code.as_str());
            }
            Settling {
                started: Instant::now(),
                span: tracing::info_span!("verification.settle"),
                refused: matches!(settlement, ClaimSettlement::Requeue(Requeue::Defer(_))),
            }
        });
        self.runner
            .settle(self.tenant, &self.run, self.admitted, settlement)
            .instrument(settling.span.clone())
            .await
    }
}

/// One claim committed after shutdown began, borrowed to release it.
pub(crate) struct LateRelease<'a> {
    /// The runner whose queue releases it.
    runner: &'a VerifierRunner,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The claimed execution, whose lease token fences the release.
    run: &'a ClaimedExecution,
    /// When the run was admitted; see [`AttemptClaim::admitted`].
    admitted: Instant,
}

impl LateRelease<'_> {
    /// Commit [`ClaimSettlement::Release`] through [`VerifierRunner::settle`]
    /// in the claim's one settlement span.
    ///
    /// # Errors
    /// As [`VerifierRunner::settle`].
    ///
    /// # Panics
    /// As [`VerifierRunner::settle`].
    pub(crate) async fn settle(self) -> Result<Settled, CommitError> {
        self.runner
            .settle(
                self.tenant,
                self.run,
                self.admitted,
                &ClaimSettlement::Release,
            )
            .instrument(tracing::info_span!("verification.settle"))
            .await
    }
}

/// The facts claimed `run` froze, whose deadline is anchored at `claimed_at`.
const fn claim_facts(run: &ClaimedExecution, claimed_at: tokio::time::Instant) -> ClaimFacts {
    ClaimFacts {
        execution_id: run.lease.execution_id,
        attempt: run.attempt,
        max_attempts: run.max_attempts,
        exhausted: run.exhausted,
        claimed_at,
        age: run.age,
        remaining: run.remaining,
    }
}

/// Owner of claiming, executing, staging, and settling Verifier executions.
pub struct VerifierRunner {
    /// Server state every engine reads Cards, evidence, and traces through.
    state: VerificationState,
    /// The process's hosted block capacity every engine is built over.
    blocks: Arc<HostedBlocks>,
    /// Wyrd Postgres owner that opens every tenant-scoped claim and
    /// settlement transaction.
    postgres: WyrdPostgres,
    /// Operator pool for the cross-tenant runnable list.
    operator: OperatorPool,
    /// Queue policies and transitions.
    queue: VerifierExecutionQueue,
    /// Shared claim loop owning durable claims, shutdown, and drain.
    claims: ClaimLoop,
    /// The process's Scribe outbox every history is recorded on.
    outbox: Arc<ScribeOutbox>,
    /// Scorer of a scheduled window's drift requirements.
    drift: DriftEngine,
    /// Renewal of every in-flight run's lease.
    renewal: Arc<LeaseRenewal>,
    /// Group commit of completed runs and selected progress.
    commits: GroupCommit,
    /// Runtime bounds.
    limits: RuntimeLimits,
    /// Test-only scripted engine outcomes.
    #[cfg(any(test, feature = "test-support"))]
    script: Option<EngineScript>,
}

impl VerifierRunner {
    /// Tie the not-yet-started attempt `span` of a manual `run` to the
    /// request that enqueued it.
    ///
    /// The span links to the request's span, carrying the caller's own
    /// sampled flag, and starts under this server's tenant span sink, so a
    /// sampled caller's attempt and its catalog descendants reach the
    /// tenant's trace copy as a trace linked to the request, while the
    /// operator samples the attempt by its own policy. The attempt is marked
    /// continued, so a gateway call inside it captures its attempt spans in
    /// the attempt's trace. Scheduled runs have no cause and stay out of the
    /// tenant copy. This must run before the span is first entered;
    /// afterwards it does nothing.
    fn trace(&self, span: &tracing::Span, run: &ClaimedExecution) {
        let Some(cause) = &run.cause else {
            return;
        };
        wyrd_telemetry::serve_linked_work(
            span,
            &cause.trace_id,
            &cause.span_id,
            cause.sampled,
            self.state.bifrost.tenant_span_sink().as_ref(),
        );
    }

    /// Build a runner over `state`'s Wyrd Postgres owner, the operator pool,
    /// and the hosted `blocks`, each running execution holding one permit of
    /// `capacity`, the execution capacity group snapshot handoff shares.
    ///
    /// The runner carries no coordination clock: queue availability, claims,
    /// leases, renewals, retries, and settlements are decided and stamped by
    /// PostgreSQL. It keeps [`Instant`] for its own elapsed-time telemetry and
    /// deadlines and the producer's wall clock only for the event facts a
    /// result carries.
    #[must_use]
    pub fn new(
        state: VerificationState,
        blocks: Arc<HostedBlocks>,
        operator: OperatorPool,
        queue: VerifierExecutionQueue,
        outbox: Arc<ScribeOutbox>,
        capacity: Arc<Semaphore>,
        limits: RuntimeLimits,
    ) -> Self {
        let postgres = state.postgres.wyrd().clone();
        Self {
            claims: ClaimLoop::new(
                postgres.clone(),
                None,
                capacity,
                Some(state.verification.submissions().sink().accepted()),
                &limits,
            ),
            renewal: Arc::new(LeaseRenewal::new(postgres.clone(), queue, limits.lease)),
            commits: GroupCommit::new(&postgres, queue),
            drift: DriftEngine::new(state.clone(), limits.execution_timeout),
            state,
            blocks,
            postgres,
            operator,
            queue,
            outbox,
            limits,
            #[cfg(any(test, feature = "test-support"))]
            script: None,
        }
    }

    /// Consult `script` before the real engine.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_engine_script(mut self, script: EngineScript) -> Self {
        self.script = Some(script);
        self
    }

    /// Let `crash` panic this runner's loop.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_crash(mut self, crash: CapabilityCrash) -> Self {
        self.commits.arm_crash(crash.clone());
        self.claims.arm_crash(crash);
        self
    }

    /// Claim and run executions until `stop` is cancelled, then drain.
    ///
    /// Delegates to the shared [`ClaimLoop`]: each turn claims one execution per
    /// due tenant, most overdue first, and spawns its execution; on
    /// `stop` no further claim is admitted (an uncommitted claim rolls back
    /// and a claim committed after `stop` is released unexecuted), executions
    /// spawned before `stop` get the drain grace to settle, and any still
    /// running are then cancelled and release their leases before this
    /// returns.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, and under
    /// `test-support` when a test armed a runner crash. The in-flight
    /// executions are aborted with the task and keep their leases until
    /// expiry.
    pub(crate) async fn run_claims(self: &Arc<Self>, stop: CancellationToken) {
        self.claims.run(self, stop).await;
    }

    /// Renew the lease of every in-flight execution until `stop` is
    /// cancelled; the engine cancels it once [`Self::run_claims`] returned.
    /// Lifecycle versions are published until then too, those of draining
    /// claims included, and settled jobs are removed once they are proven
    /// published.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, or when the
    /// held-lease lock is poisoned.
    pub(crate) async fn run_renewals(&self, stop: CancellationToken) {
        tokio::join!(
            self.renewal.run(stop.clone()),
            self.run_publication(stop.clone()),
            self.run_retirement(stop)
        );
    }

    /// Resolve the claimed execution's target inside the claim transaction,
    /// through the one read route every Verifier execution shares.
    ///
    /// The target is rechecked here because its Cards can change while the
    /// execution waits in the queue. A refused target resolves to the error
    /// the execution terminates with: [`VERIFIER_UNAVAILABLE`] for a Verifier
    /// that is gone, inactive, or not a Verifier, otherwise the refusal's own
    /// public error, as acceptance would have settled it.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the target read fails, which aborts the
    /// claim transaction so the claim rolls back without consuming an
    /// attempt.
    async fn resolve(
        &self,
        conn: &mut TenantConn<'_>,
        run: &ClaimedExecution,
    ) -> Result<Result<Arc<Target>, VerificationError>, SqlError> {
        let tenant = conn.data_tenant_id();
        let resolved = self
            .state
            .verification
            .verifier_cards()
            .resolve(
                Db::Conn(conn.transaction()),
                tenant,
                &run.verifier_card_uid,
                &run.card_uid,
            )
            .await?;
        Ok(resolved.map_err(|refusal| {
            tracing::warn!(execution_id = %run.lease.execution_id, ?refusal, "the execution's target cannot run");
            match refusal {
                EnqueueRefusal::NotReady(VerifierReadiness::VerifierUnavailable) => {
                    failure(VERIFIER_UNAVAILABLE, "the Verifier Card cannot be loaded")
                }
                refusal => refusal.error(),
            }
        }))
    }

    /// Supply each deferred input `spec` declares and `evidence` lacks from
    /// the evidence the execution's exact Verifier accepted for its pull
    /// request's head commit, recording each acceptance in `state`.
    ///
    /// Only a pull request execution has a source to match. An input whose
    /// acceptance is not fenced stays missing, and the engine parks its
    /// consumers; accepted evidence is read on every claim, so a lost wake
    /// loses nothing.
    ///
    /// # Errors
    /// Returns [`EngineOutcome::Deferred`] when an acceptance cannot be read
    /// now or is not visible yet, so it is never mistaken for absence, and
    /// [`EngineOutcome::Retry`] when the state writer is stale.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when an acceptance must start the
    /// state's background flush.
    async fn deferred(
        &self,
        tenant: DataTenantId,
        run: &ClaimedExecution,
        spec: &VerifierSpec,
        system: PrincipalId,
        state: &HostedRunState,
        evidence: &mut BTreeMap<SlotName, InputDeclaration>,
    ) -> Result<(), EngineOutcome> {
        let Some(Source::PullRequest(pull_request)) = &state.admission().source else {
            return Ok(());
        };
        let missing: Vec<&SlotName> = spec
            .inputs
            .iter()
            .filter(|(name, slot)| slot.is_deferred() && !evidence.contains_key(*name))
            .map(|(name, _)| name)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let unavailable = |error: &dyn std::fmt::Display| {
            tracing::info!(execution_id = %run.lease.execution_id, %error, "deferred evidence cannot be read now");
            ReadFailure::EvidenceUnreadable
        };
        let query = self
            .reader(tenant, system, Some(&run.authority))
            .await
            .map_err(|error| unavailable(&error))?;
        let records = InputResolver::new(&query, None);
        let source = EvidenceSource {
            host: &pull_request.host,
            repository_id: &pull_request.repository_id,
            commit: &pull_request.head.sha,
        };
        let custody = DeferredEvidence::new(&self.state, tenant);
        for slot in missing {
            let accepted = custody
                .accepted(
                    &records,
                    source,
                    slot,
                    std::slice::from_ref(&run.verifier_card_uid),
                )
                .await
                .map_err(|error| unavailable(&error))?;
            let Some(accepted) = accepted.into_values().next() else {
                continue;
            };
            state
                .accept_evidence(slot, accepted.published.evidence_id)
                .map_err(|error| {
                    EngineOutcome::classify(
                        run.lease.execution_id,
                        EngineError::Checkpoint(error.to_string()),
                    )
                })?;
            evidence.insert(slot.clone(), accepted.published.value);
        }
        Ok(())
    }

    /// Run `verifier` over the claimed execution's input: its drift checks,
    /// accepted routes and application Run, and the evidence `restore`
    /// returns with the graph it restored from `state`.
    ///
    /// The engine executes as the authority accepted with the execution,
    /// executed by `system`, with model calls attributed to the verified Card
    /// and the submission's application Run. With `defer_unlanded_traces`,
    /// which the claim's decision sets before its last attempt, a
    /// not-yet-landed trace stops the attempt, so the queue retries the same
    /// execution under its backoff; otherwise it is judged inconclusive and
    /// the execution completes under the Verifier's decision rule. The engine records its
    /// progress in `state` and runs until its writer's deadline, with every
    /// approval occurrence `state` recorded that has an accepted decision
    /// decided, read again on every claim so a lost wake loses nothing.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    #[expect(
        clippy::too_many_arguments,
        reason = "one claimed attempt's tenant, claim, Verifier, principal, state, telemetry, host work, trace policy, input, and restore"
    )]
    async fn dispatch(
        &self,
        tenant: DataTenantId,
        run: &ClaimedExecution,
        verifier: &Target,
        system: PrincipalId,
        state: &Arc<HostedRunState>,
        telemetry: &ExecutionTelemetry,
        work: &HostWork,
        defer_unlanded_traces: bool,
        (drift, routes, run_id): (
            DriftChecks,
            &BTreeMap<TaskId, ExecutionRoute>,
            Option<RunId>,
        ),
        restore: impl FnOnce(VerificationGraph) -> Result<Restored, EngineError>,
    ) -> EngineOutcome {
        let caller = Caller::accepted(&run.authority, system);
        let verifier_scope = CardPermissionScope::version(
            verifier.verifier.kind.clone(),
            verifier.verifier.name.clone(),
            run.verifier_card_uid.clone(),
        );
        let engine = telemetry.time(Phase::Setup, || {
            self.blocks.engine(
                &self.state,
                Execution {
                    caller: &caller,
                    verifier: &verifier_scope,
                    routes,
                    subject: GatewayCallContext {
                        workload_card_uid: run
                            .owner_card_uid
                            .as_ref()
                            .or_else(|| run.authority.owning_root())
                            .cloned(),
                        subject_card_uid: Some(run.card_uid.clone()),
                        run_id,
                        deployment_environment: run.deployment_environment.clone(),
                    },
                    defer_unlanded_traces,
                    drift,
                    clock: telemetry.clock(),
                    envelopes: telemetry.envelopes(),
                    execution: Some(state.clone()),
                    mode: ExecutionMode::Queued,
                    pull_request: match &state.admission().source {
                        Some(Source::PullRequest(pull_request)) => Some(PullRequestSource {
                            execution_id: run.lease.execution_id,
                            repository: run.card_uid.clone(),
                            activation: pull_request.clone(),
                        }),
                        _ => None,
                    },
                },
            )
        });
        let approvals = state.approvals();
        let decisions = match self.decisions(tenant, run, system, &approvals).await {
            Ok(decisions) => decisions,
            Err(unread) => return unread.into(),
        };
        let (engine, evidence) = match restore(engine) {
            Ok(restored) => restored,
            Err(error) => return EngineOutcome::classify(run.lease.execution_id, error),
        };
        let engine = engine
            .with_approvals(decisions)
            .with_host_work(work.clone());
        match engine
            .run(Arc::clone(&verifier.spec), evidence, state.deadline())
            .await
        {
            Ok(outcome) => EngineOutcome::Completed(outcome),
            Err(error) => EngineOutcome::classify(run.lease.execution_id, error),
        }
    }

    /// The accepted decision of each recorded approval occurrence in
    /// `recorded`, keyed by its step, fanout item, and repeat iteration.
    ///
    /// # Errors
    /// Returns [`ReadFailure::ApprovalsUnreadable`] when a decision cannot be
    /// read now or is not visible yet, so it is never mistaken for absence.
    async fn decisions(
        &self,
        tenant: DataTenantId,
        run: &ClaimedExecution,
        system: PrincipalId,
        recorded: &[RecordedApproval],
    ) -> Result<Decisions, ReadFailure> {
        if recorded.is_empty() {
            return Ok(Decisions::new());
        }
        let unavailable = |error: &dyn std::fmt::Display| {
            tracing::info!(execution_id = %run.lease.execution_id, %error, "approval decisions cannot be read now");
            ReadFailure::ApprovalsUnreadable
        };
        let query = self
            .reader(tenant, system, Some(&run.authority))
            .await
            .map_err(|error| unavailable(&error))?;
        let ids: Vec<ApprovalId> = recorded
            .iter()
            .map(|recorded| recorded.approval_id)
            .collect();
        let mut decided = ApprovalDecisions::new(&self.state, tenant)
            .decided(
                &InputResolver::new(&query, None),
                run.lease.execution_id,
                &ids,
            )
            .await
            .map_err(|error| unavailable(&error))?;
        Ok(recorded
            .iter()
            .filter_map(|recorded| {
                let occurrence = &recorded.occurrence;
                decided.remove(&recorded.approval_id).map(|receipt| {
                    (
                        (
                            occurrence.step.clone(),
                            occurrence.item,
                            occurrence.iteration,
                        ),
                        receipt,
                    )
                })
            })
            .collect())
    }

    /// [`Self::reading`] of the deferred evidence and approval decision tables.
    ///
    /// # Errors
    /// As [`Self::reading`].
    async fn reader(
        &self,
        tenant: DataTenantId,
        system: PrincipalId,
        served: Option<&AcceptedAuthority>,
    ) -> Result<AuthorizedQueryRunner, SystemReadAuthorityError> {
        self.reading(tenant, system, served, ["evidence", "approvals"])
            .await
    }

    /// A query caller reading as the tenant's `system` principal, granted only
    /// `tables` of the verification namespace, and
    /// serving `served`, a run's accepted authority, when given.
    ///
    /// # Errors
    /// Returns the [`SystemReadAuthorityError`] when the authority cannot be
    /// built.
    async fn reading<const N: usize>(
        &self,
        tenant: DataTenantId,
        system: PrincipalId,
        served: Option<&AcceptedAuthority>,
        tables: [&str; N],
    ) -> Result<AuthorizedQueryRunner, SystemReadAuthorityError> {
        let tables = tables.map(|name| TableRef::new(BifrostNamespace::Verification, name));
        let mut read = SystemReadAuthority::resolve(
            &self.state.bifrost,
            &self.state.postgres,
            tenant,
            Some(system),
            &tables,
        )
        .await?;
        if let Some(served) = served {
            read = read.serving(served);
        }
        Ok(AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        ))
    }

    /// Apply `settlement` to claimed `run` in one tenant transaction fenced by
    /// its lease token, and report what was committed.
    ///
    /// The queue marks the committed change for [`Self::run_publication`].
    /// `admitted` is when `run` was submitted, which a benchmark times a
    /// committed win from.
    ///
    /// A completion first joins the group commit through [`GroupCommit`],
    /// which settles it in one transaction with the tenant's other completing
    /// runs. A failed batch returns its error, so the claim's next offer
    /// joins a later batch; only when no flush task remains does the run
    /// settle alone.
    ///
    /// # Errors
    /// Returns [`CommitError`] when the transaction or the batch holding the
    /// run fails; nothing is applied.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn settle(
        &self,
        tenant: DataTenantId,
        run: &ClaimedExecution,
        admitted: Instant,
        settlement: &ClaimSettlement<Completion>,
    ) -> Result<Settled, CommitError> {
        if let ClaimSettlement::Complete(completion) = settlement
            && let Some(settled) = self
                .commits
                .complete(tenant, completion.clone(), admitted)
                .await?
        {
            return Ok(applied(settled, Settled::Completed));
        }
        Ok(self.settle_alone(tenant, run, admitted, settlement).await?)
    }

    /// Apply `settlement` to claimed `run` in its own tenant transaction,
    /// outside the group commit, answering as [`Self::settle`] does.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the transaction fails; nothing is applied.
    ///
    /// # Panics
    /// As [`Self::settle`].
    async fn settle_alone(
        &self,
        tenant: DataTenantId,
        run: &ClaimedExecution,
        admitted: Instant,
        settlement: &ClaimSettlement<Completion>,
    ) -> Result<Settled, SqlError> {
        let lease = run.lease;
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let mut completed = None;
        let outcome = match settlement {
            ClaimSettlement::Complete(completion) => {
                let settlement = completion.settle(&mut conn).await?;
                completed = Some(settlement);
                applied(settlement, Settled::Completed)
            }
            ClaimSettlement::Requeue(Requeue::Retry(error)) => {
                tracing::warn!(
                    execution_id = %lease.execution_id,
                    code = %error.code,
                    message = %error.message,
                    "verification attempt failed"
                );
                match self.queue.retry(&mut conn, lease, error).await? {
                    RetryOutcome::Scheduled(_) => Settled::Retrying,
                    RetryOutcome::Exhausted => Settled::Exhausted,
                    RetryOutcome::StaleLease => Settled::Stale,
                }
            }
            ClaimSettlement::Terminate(status, error) => {
                let terminal = terminal_status(*status);
                applied(
                    self.queue
                        .terminate(&mut conn, lease, terminal, error)
                        .await?,
                    Settled::Terminated(execution_status(terminal)),
                )
            }
            ClaimSettlement::Release => released(
                self.queue
                    .release(&mut conn, lease, chrono::Duration::zero())
                    .await?,
                Settled::Released,
            ),
            ClaimSettlement::Requeue(Requeue::Defer(error)) => {
                tracing::info!(
                    execution_id = %lease.execution_id,
                    code = %error.code,
                    message = %error.message,
                    "verification execution deferred by admission backpressure"
                );
                released(
                    self.queue.release(&mut conn, lease, self.poll()).await?,
                    Settled::Deferred,
                )
            }
            ClaimSettlement::Requeue(Requeue::Park(recheck)) => {
                let recheck = chrono::Duration::from_std(*recheck)
                    .unwrap_or_else(|_| chrono::Duration::zero());
                released(
                    self.queue.release(&mut conn, lease, recheck).await?,
                    Settled::Parked,
                )
            }
        };
        conn.commit().await?;
        if let Some(settlement) = completed {
            record_commit(admitted, settlement);
        }
        Ok(outcome)
    }

    /// The poll interval, after which deferred work is due again.
    fn poll(&self) -> chrono::Duration {
        chrono::Duration::from_std(self.limits.poll_interval)
            .unwrap_or_else(|_| chrono::Duration::seconds(1))
    }
}

impl LeasedWork for VerifierRunner {
    type Claim = AttemptClaim;
    type Change = ();

    const CAPABILITY: RuntimeCapability = RuntimeCapability::Runner;
    /// Verifier activity is counted per kind by [`ExecutionTelemetry`].
    const ACTIVE_GAUGE: Option<&'static str> = None;

    /// Every tenant with runnable executions, most overdue first.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the cross-tenant read fails.
    async fn due_tenants(&self) -> Result<Vec<DataTenantId>, SqlError> {
        Ok(self
            .queue
            .tenants_with_runnable_executions(&self.operator)
            .await?)
    }

    /// Claim up to `limit` of the tenant's runnable runs in one statement,
    /// each under its own fresh lease, and resolve what each needs in the
    /// same transaction. A run whose target is refused reads the tenant
    /// SYSTEM principal its record needs.
    ///
    /// Each claimed run gets its `verification.attempt` span only once its
    /// row names the run's scrubbed identity and cause, so
    /// [`VerifierRunner::trace`] can install its link and sink before the
    /// span starts. The shared claim statement is then recorded on each
    /// attempt as a `claim` child carrying the statement's duration and the
    /// batch size, so every attempt's trace still covers claim to settlement.
    /// Each Verifier resolves inside its attempt, which travels with the
    /// claim to settlement. A failed claim opens no attempt.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a claim, SYSTEM, or Verifier read fails;
    /// the caller's transaction then rolls every claim of the batch back.
    async fn claim(
        &self,
        conn: &mut TenantConn<'_>,
        limit: u32,
    ) -> Result<(Vec<AttemptClaim>, ()), SqlError> {
        let lease = chrono::Duration::from_std(self.limits.lease)
            .unwrap_or_else(|_| chrono::Duration::minutes(10));
        let mut claims = Vec::with_capacity(limit as usize);
        let resolving = Instant::now();
        let deadline = chrono::Duration::from_std(self.limits.execution_timeout)
            .unwrap_or_else(|_| chrono::Duration::minutes(5));
        let claimed = self.queue.claim(conn, lease, deadline, limit).await?;
        let statement_us = u64::try_from(resolving.elapsed().as_micros()).unwrap_or(u64::MAX);
        let batch = claimed.len();
        for run in claimed {
            let span = tracing::info_span!(
                "verification.attempt",
                execution_id = %run.lease.execution_id,
                attempt = run.attempt,
                mode = ExecutionMode::Queued.as_str(),
                origin = run.origin.as_str(),
                task_start_delay_us = Empty,
                outcome = Empty,
                error_code = Empty,
                otel.status_code = Empty,
            );
            self.trace(&span, &run);
            drop(tracing::info_span!(
                parent: &span,
                "claim",
                operation = "verification.executions.claim",
                statement_us,
                batch,
            ));
            let verifier = async {
                let verifier = match self.resolve(conn, &run).await? {
                    Ok(target) => Ok(target),
                    Err(error) => Err(Refused {
                        error,
                        system: system_principal_id(conn)
                            .await
                            .map_err(SqlError::Query)?
                            .map(PrincipalId::new),
                    }),
                };
                // Bound before `verification.load` ends, so the load span is routed too.
                if let Ok(target) = &verifier
                    && let Some(system) = system_principal(target.system_principal)
                {
                    wyrd_telemetry::bind_tenant_route(wyrd_telemetry::TenantSpanRoute {
                        tenant: run.authority.principal.tenant_id,
                        attribution: Caller::accepted(&run.authority, system).attribution(),
                    });
                }
                Ok::<_, SqlError>(verifier)
            }
            .instrument(tracing::info_span!(parent: &span, "verification.load"))
            .instrument(span.clone())
            .await?;
            claims.push(AttemptClaim {
                run,
                verifier,
                loaded: (resolving, Instant::now()),
                span,
            });
        }
        Ok((claims, ()))
    }

    /// A claim changes nothing but the runs it leases.
    fn committed(&self, _tenant: DataTenantId, (): ()) {}

    /// Execute one claimed run and apply its single transition.
    ///
    /// Records a run's spawn-to-first-execution delay since `spawned_at` on
    /// its attempt span. The claim loop tracks the task until settlement. Cancellation through `abandon`
    /// (shutdown past its grace) stops the execution and releases the lease;
    /// a retryable failure observed after `stop` is also released rather than
    /// charged an attempt, since the process, not the run, failed. Resolves
    /// to `true` when admission backpressure deferred the work.
    ///
    /// # Panics
    /// As [`HostedLease::attempt`].
    async fn process(
        self: Arc<Self>,
        tenant: DataTenantId,
        claim: AttemptClaim,
        stop: CancellationToken,
        abandon: CancellationToken,
        spawned_at: Instant,
    ) -> bool {
        let admitted = claim.admitted();
        let AttemptClaim {
            run,
            verifier,
            loaded,
            span,
        } = claim;
        span.record(
            "task_start_delay_us",
            u64::try_from(spawned_at.elapsed().as_micros()).unwrap_or(u64::MAX),
        );
        let lease = HostedLease {
            runner: self,
            tenant,
            run: Arc::new(run),
            admitted,
            attempt: span.clone(),
            settling: None,
        };
        Box::pin(lease.attempt(verifier, loaded, stop, abandon))
            .instrument(span)
            .await
    }

    /// Release a run claimed after shutdown began, with its attempt refunded
    /// and without executing it.
    ///
    /// Uses the same fenced release transition as the drain, inside the run's
    /// attempt span. A failed release is logged; the lease then expires into
    /// a reclaim.
    ///
    /// # Panics
    /// As [`LateRelease::settle`].
    async fn release_late(&self, tenant: DataTenantId, claim: &AttemptClaim) {
        let run = &claim.run;
        let late = LateRelease {
            runner: self,
            tenant,
            run,
            admitted: claim.admitted(),
        };
        match SubmissionQueue::release(late)
            .instrument(claim.span.clone())
            .await
        {
            Ok(settled) => {
                tracing::info!(execution_id = %run.lease.execution_id, outcome = settled.label(), "claim committed after shutdown began; released");
            }
            Err(error) => {
                tracing::error!(execution_id = %run.lease.execution_id, %error, "releasing a claim committed after shutdown failed; the lease will expire");
            }
        }
    }
}

impl HostedLease {
    /// Drive this claimed run through [`Claim::run`] inside its attempt span.
    ///
    /// The deadline counts from when the claim statement began, so target
    /// loading and handoff spend it. The run's lease is registered for
    /// renewal until its settlement returns; losing it stops the work at once
    /// without settling, and cancelling `abandon` releases it, either only
    /// once the host work it started has ended.
    /// One [`ExecutionTelemetry`] owns the attempt's metrics: it counts the
    /// attempt once classified, holds the per-kind active gauge until it
    /// drops, and emits the phase, overhead, failure, and claim-to-settlement
    /// series. This method adds the queued-only series: the
    /// PostgreSQL-measured queue wait, the `load` and `settlement` phases,
    /// and — only once a terminal outcome is durably settled — the run's
    /// trigger-to-terminal latency: its age at claim plus this attempt's
    /// elapsed [`Instant`] time.
    /// A settled deferral spends no attempt, so it records only its span's
    /// outcome and none of these series.
    /// Returns whether admission backpressure deferred the run.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, or when the
    /// held-lease lock is poisoned.
    async fn attempt(
        mut self,
        verifier: Result<Arc<Target>, Refused>,
        loaded: (Instant, Instant),
        stop: CancellationToken,
        abandon: CancellationToken,
    ) -> bool {
        let (runner, run) = (Arc::clone(&self.runner), Arc::clone(&self.run));
        let (runner, tenant, run) = (&*runner, self.tenant, &*run);
        let started = Instant::now();
        // The claim statement began after `loaded.0`, so target loading and
        // handoff spend the deadline it read.
        let claimed_at = tokio::time::Instant::from_std(loaded.0);
        let telemetry = ExecutionTelemetry::start(ExecutionMode::Queued, Some(loaded.0));
        telemetry.record_phase(Phase::Load, loaded.0, loaded.1);
        let origin = run.origin.as_str().to_owned();
        let held = runner.renewal.hold(tenant, run.lease.token, &abandon);
        let served = verifier.is_ok().then_some(&run.authority);
        let host = HostedClaim::new(runner, tenant, run, served, &telemetry);
        let (system, target) = match verifier {
            Ok(ref target) => (
                target.system_principal,
                ClaimTarget::Ready {
                    target,
                    spec: &target.spec,
                    verifier: &target.verifier,
                    subject: &target.subject,
                },
            ),
            Err(Refused { error, system }) => (system, ClaimTarget::Refused { error }),
        };
        let claim = Claim {
            facts: claim_facts(run, claimed_at),
            system: system_principal(system),
            target,
            lost: held.lost().clone(),
            stop,
            abandon,
        };
        let settled = claim.run(&host, &mut self).await;
        drop(held);
        let refused = self.settling.is_some_and(|settling| {
            telemetry.record_phase(Phase::Settlement, settling.started, Instant::now());
            settling.refused
        });
        let outcome = match settled {
            Ok(settled) => settled.label(),
            Err(error) => {
                tracing::error!(execution_id = %run.lease.execution_id, %error, "verification settlement failed; the lease will expire");
                "settlement_failed"
            }
        };
        let span = &self.attempt;
        span.record("outcome", outcome);
        let failed = !matches!(outcome, "completed" | "released" | "deferred" | "parked");
        if failed {
            span.record("otel.status_code", "ERROR");
        }
        if run.origin == ExecutionOrigin::PULL_REQUEST
            && matches!(
                outcome,
                "parked" | "completed" | "exhausted" | "cancelled" | "timed_out" | "errored"
            )
        {
            GithubDeliveries::spawn(runner.state.clone(), tenant, run.lease.execution_id);
        }
        if matches!(outcome, "deferred" | "parked") {
            return refused;
        }
        metrics::histogram!(
            wyrd_server_foundation::metrics::VERIFICATION_QUEUE_WAIT_SECONDS,
            "origin" => origin.clone()
        )
        .record(run.queue_wait.as_secs_f64());
        if matches!(
            outcome,
            "completed" | "exhausted" | "cancelled" | "timed_out" | "errored"
        ) {
            metrics::histogram!(
                wyrd_server_foundation::metrics::VERIFICATION_TRIGGER_TO_TERMINAL_SECONDS,
                "origin" => origin,
                "outcome" => outcome
            )
            .record((run.age + started.elapsed()).as_secs_f64());
        }
        telemetry.finish(outcome, failed);
        refused
    }
}

/// `system`, when it is an active `UUIDv7` SYSTEM principal an execution can
/// run and be attributed as.
fn system_principal(system: Option<PrincipalId>) -> Option<PrincipalId> {
    system.filter(|principal| principal.as_uuid().get_version_num() == 7)
}

/// `settled` when `settlement` applied, else a stale lease.
const fn applied(settlement: Settlement, settled: Settled) -> Settled {
    match settlement {
        Settlement::Applied | Settlement::Replayed => settled,
        Settlement::StaleLease => Settled::Stale,
    }
}

/// `settled` when a release returned the run to the queue, else a stale
/// lease.
const fn released(status: Option<VerificationExecutionStatus>, settled: Settled) -> Settled {
    match status {
        Some(_) => settled,
        None => Settled::Stale,
    }
}

/// The execution status a terminal status records.
const fn execution_status(status: TerminalStatus) -> VerificationExecutionStatus {
    match status {
        TerminalStatus::Cancelled => VerificationExecutionStatus::Cancelled,
        TerminalStatus::TimedOut => VerificationExecutionStatus::TimedOut,
        TerminalStatus::Errored => VerificationExecutionStatus::Errored,
    }
}

/// The terminal status a recorded failure's `status` settles; any status
/// but a cancellation or timeout errors.
const fn terminal_status(status: VerificationExecutionStatus) -> TerminalStatus {
    match status {
        VerificationExecutionStatus::Cancelled => TerminalStatus::Cancelled,
        VerificationExecutionStatus::TimedOut => TerminalStatus::TimedOut,
        _ => TerminalStatus::Errored,
    }
}

/// An execution failure with a stable `code` and fixed public `message`.
///
/// The error is persisted and exposed in execution status, so `message` names only
/// the failed operation; dependency causes go to the diagnostic log instead.
fn failure(code: &str, message: &str) -> VerificationError {
    VerificationError {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

/// Test-only queue of engine outcomes consulted before the real engine.
///
/// Each execution pops the next scripted outcome; an empty script falls
/// through to the real engine. While held, executions that popped an
/// outcome queued by [`push`](Self::push) wait until
/// [`release`](Self::release) or cancellation, so a test can observe or shut
/// down in-flight work deterministically; outcomes queued by
/// [`push_unheld`](Self::push_unheld) return at once.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
pub struct EngineScript {
    /// Scripted outcomes, oldest first, each with whether it obeys the hold.
    outcomes: Arc<Mutex<VecDeque<(EngineOutcome, bool)>>>,
    /// Whether executions are held before returning.
    held: Arc<Sender<bool>>,
    /// Executions that have taken a scripted outcome.
    entered: Arc<AtomicUsize>,
    /// Whether each scripted execution leaves host work running that
    /// settles only once released.
    host_work: Arc<Sender<bool>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Default for EngineScript {
    /// An empty, unheld script.
    fn default() -> Self {
        Self {
            outcomes: Arc::default(),
            held: Arc::new(Sender::new(false)),
            entered: Arc::default(),
            host_work: Arc::new(Sender::new(false)),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl EngineScript {
    /// Queue `outcome` for the next execution.
    ///
    /// # Panics
    /// Panics when the script lock is poisoned.
    pub fn push(&self, outcome: EngineOutcome) {
        self.outcomes
            .lock()
            .expect("engine script lock")
            .push_back((outcome, true));
    }

    /// Queue `outcome` for the next execution, returning even while held.
    ///
    /// # Panics
    /// Panics when the script lock is poisoned.
    pub fn push_unheld(&self, outcome: EngineOutcome) {
        self.outcomes
            .lock()
            .expect("engine script lock")
            .push_back((outcome, false));
    }

    /// Hold scripted executions until [`release`](Self::release).
    pub fn hold(&self) {
        self.held.send_replace(true);
    }

    /// Let held executions return.
    pub fn release(&self) {
        self.held.send_replace(false);
    }

    /// Make each later scripted execution start host work that outlives it
    /// until [`release_host_work`](Self::release_host_work), as a block
    /// dropped mid-call would.
    pub fn hold_host_work(&self) {
        self.host_work.send_replace(true);
    }

    /// Let held host work end.
    pub fn release_host_work(&self) {
        self.host_work.send_replace(false);
    }

    /// Executions that have taken a scripted outcome so far.
    #[must_use]
    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    /// Pop the next outcome, waiting while held unless it was queued unheld,
    /// leaving held host work to `work` while host work is held.
    ///
    /// # Panics
    /// Panics when the script lock is poisoned.
    async fn next(&self, work: &HostWork) -> Option<EngineOutcome> {
        let (outcome, obeys_hold) = self
            .outcomes
            .lock()
            .expect("engine script lock")
            .pop_front()?;
        if *self.host_work.borrow() {
            let mut held = self.host_work.subscribe();
            work.adopt(async move {
                let _ = held.wait_for(|held| !held).await;
            });
        }
        self.entered.fetch_add(1, Ordering::SeqCst);
        if obeys_hold {
            let mut held = self.held.subscribe();
            let _ = held.wait_for(|held| !held).await;
        }
        Some(outcome)
    }
}
