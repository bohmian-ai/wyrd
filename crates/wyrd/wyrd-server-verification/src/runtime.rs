//! The supervised verification runtime: scheduler, Verifier runner, Drift
//! baseline fitter, and Operator delivery worker.
//!
//! [`VerificationRuntime`] is the one owner `BoundServer::run` spawns. It
//! composes up to four capability tasks, restarts any that exits or panics
//! while the server is running, publishes their liveness through
//! [`VerificationHealth`], and on shutdown lets each drain before returning.
//! The durable queue in `wyrd.verifier_executions` is the only record of work; the
//! runtime holds no process-local registry, so any process may crash and
//! another reclaims its leases.

use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task::{Id, JoinSet};
use tokio_util::sync::CancellationToken;
use vala_verify::SubmissionReservation;
use vala_verify_history::{Admission, HistoryKey};
use wyrd_runtime::resources::WorkloadManager;
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::error::WyrdError;
use wyrd_sql::queries::verifier_executions::VerifierExecutionQueue;

use crate::domain_state::VerificationState;
use crate::history::FrameOwner;
#[cfg(any(test, feature = "test-support"))]
use wyrd_server_auth::operators::OperatorSecrets;
use wyrd_server_foundation::EngineWorker;
use wyrd_server_outbox::{ResultRow, ScribeOutbox};

use crate::cache::VerifierCardCache;
use crate::control::service::{HostedEngine, ScribeRecording};
use crate::hosted::blocks::HostedBlocks;
use crate::submissions::{Queued, QueuedInput, SubmissionOutbox, SubmissionQueue, SubmissionSink};

use crate::authority::BackgroundAuthority;
use crate::drift::DriftEngine;
#[cfg(any(test, feature = "test-support"))]
use crate::fault::PublicationFault;
use crate::fitter::BaselineFitter;
use crate::groups::GroupPoller;
use crate::health::{RuntimeCapability, VerificationHealth};
#[cfg(any(test, feature = "test-support"))]
use crate::operators::ProviderEndpoints;
use crate::operators::{OperatorDelivery, OperatorWorker, TestSendLimit};
#[cfg(any(test, feature = "test-support"))]
use crate::runner::EngineScript;
use crate::runner::VerifierRunner;
use crate::scheduler::VerificationScheduler;

/// Capacity for one queued execution: its queue slot and its input's Scribe
/// slot, released when dropped unused.
pub(crate) type SubmissionCapacity = SubmissionReservation<ScribeRecording, SubmissionQueue>;

/// The one engine this process composed.
enum Engine {
    /// Runs Verifiers on hosted blocks, and submits queued work.
    Hosting(HostedEngine),
    /// Submits queued work for the processes that run Verifiers.
    QueueOnly(HostedEngine<()>),
}

/// The process's verification capabilities shared by request handlers and
/// the runtime: the one verification engine, over the hosted Verifier blocks
/// where this process runs them, the acknowledged-submission queue writer
/// with its resolved-target cache, and runtime liveness.
pub struct Verification {
    /// Liveness of the composed runtime capabilities, read by readiness.
    pub health: Arc<VerificationHealth>,
    /// The process's one verification engine.
    engine: Engine,
    /// Queue writer of submissions whose inputs Scribe acknowledged; its
    /// sink owns the resolved verification target cache.
    submissions: Arc<SubmissionOutbox>,
    /// The configured queued execution deadline, measured from admission,
    /// which also closes the execution's approval occurrences.
    execution_timeout: Duration,
    /// Provider wire adapters, shared by reaction delivery and test sends.
    delivery: OperatorDelivery,
    /// Each workspace's notification test window.
    test_sends: TestSendLimit,
}

impl Verification {
    /// Capabilities over `postgres`, recording direct executions and
    /// admission-time cancellations on `scribe`, encoding records on
    /// `workloads`' CPU lanes, hosting `blocks`, closing queued executions
    /// `execution_timeout` after admission, and notifying through `delivery`.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, because the submission
    /// writer task is spawned immediately.
    #[must_use]
    pub fn new(
        postgres: wyrd_sql::WyrdPostgres,
        scribe: Arc<ScribeOutbox>,
        workloads: WorkloadManager,
        blocks: Option<HostedBlocks>,
        execution_timeout: Duration,
        delivery: OperatorDelivery,
    ) -> Self {
        let recording = ScribeRecording::new(Arc::clone(&scribe), workloads);
        let submissions = SubmissionSink::outbox(postgres, scribe);
        let queue = SubmissionQueue::new(Arc::clone(&submissions));
        Self {
            health: Arc::default(),
            engine: match blocks {
                Some(blocks) => {
                    Engine::Hosting(HostedEngine::new(Arc::new(blocks), recording, queue))
                }
                None => Engine::QueueOnly(HostedEngine::new((), recording, queue)),
            },
            submissions,
            execution_timeout,
            delivery,
            test_sends: TestSendLimit::default(),
        }
    }

    /// The provider wire adapters.
    #[must_use]
    pub const fn delivery(&self) -> &OperatorDelivery {
        &self.delivery
    }

    /// The notification test window of each workspace.
    #[must_use]
    pub const fn test_sends(&self) -> &TestSendLimit {
        &self.test_sends
    }

    /// The process's verification engine, when this process runs Verifiers.
    #[must_use]
    pub(crate) const fn engine(&self) -> Option<&HostedEngine> {
        match &self.engine {
            Engine::Hosting(engine) => Some(engine),
            Engine::QueueOnly(_) => None,
        }
    }

    /// Reserve everything one queued execution needs, before its producer
    /// claims or stages anything.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`], holding nothing, when
    /// the submission or Scribe outbox has no reservable slot.
    pub(crate) fn reserve_submission(&self) -> Result<SubmissionCapacity, WyrdError> {
        match &self.engine {
            Engine::Hosting(engine) => engine.reserve_submission(),
            Engine::QueueOnly(engine) => engine.reserve_submission(),
        }
    }

    /// Stage `tenant`'s input `row` and admit `queued` once Scribe
    /// acknowledges that row: the one way any origin queues an execution.
    ///
    /// A lost row drops `queued`, releasing its producer's claim and closing
    /// its reply.
    pub(crate) fn submit(
        &self,
        capacity: SubmissionCapacity,
        tenant: DataTenantId,
        row: ResultRow,
        queued: Queued,
    ) {
        let input = QueuedInput::new(row, &queued);
        match &self.engine {
            Engine::Hosting(engine) => engine.submit(capacity, tenant, input, queued),
            Engine::QueueOnly(engine) => engine.submit(capacity, tenant, input, queued),
        }
    }

    /// Settle `tenant`'s `queued` submission, refused before any input was
    /// recorded, on the queue alone.
    pub(crate) fn submit_refused(
        &self,
        capacity: SubmissionCapacity,
        tenant: DataTenantId,
        queued: Queued,
    ) {
        match &self.engine {
            Engine::Hosting(engine) => engine.submit_refused(capacity, tenant, queued),
            Engine::QueueOnly(engine) => engine.submit_refused(capacity, tenant, queued),
        }
    }

    /// Stage `input` for `spec` as the first revision of `key`'s history,
    /// stored for `owner`, and admit `queued` with it selected once Scribe
    /// acknowledges every frame, the counterpart of [`Self::submit`] where the queue selects progress.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputTooLarge`], holding nothing, when
    /// the input or what `spec` must record of it exceeds a history.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    pub(crate) fn submit_history(
        &self,
        capacity: SubmissionCapacity,
        key: HistoryKey,
        owner: &FrameOwner,
        spec: &VerifierSpec,
        input: &Admission,
        queued: Queued,
    ) -> Result<(), WyrdError> {
        match &self.engine {
            Engine::Hosting(engine) => {
                engine.submit_history(capacity, key, owner, spec, input, queued)
            }
            Engine::QueueOnly(engine) => {
                engine.submit_history(capacity, key, owner, spec, input, queued)
            }
        }
    }

    /// Run queued executions with `runner` on the process's one engine until
    /// `stop` is cancelled and every claim has ended.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, and under
    /// `test-support` when a test armed a runner crash.
    async fn run_worker(&self, runner: &Arc<VerifierRunner>, stop: CancellationToken) {
        match &self.engine {
            Engine::Hosting(engine) => engine.run_worker(runner, stop).await,
            Engine::QueueOnly(engine) => engine.run_worker(runner, stop).await,
        }
    }

    /// The hosted Verifier blocks, when this process runs Verifiers.
    #[must_use]
    pub const fn blocks(&self) -> Option<&Arc<HostedBlocks>> {
        match self.engine() {
            Some(engine) => Some(engine.resources()),
            None => None,
        }
    }

    /// The acknowledged-submission queue writer.
    #[must_use]
    pub const fn submissions(&self) -> &Arc<SubmissionOutbox> {
        &self.submissions
    }

    /// The resolved verification target cache.
    #[must_use]
    pub fn verifier_cards(&self) -> Arc<VerifierCardCache> {
        self.submissions.sink().verifier_cards()
    }

    /// The configured queued execution deadline, measured from admission.
    #[must_use]
    pub const fn execution_timeout(&self) -> Duration {
        self.execution_timeout
    }

    /// The target invalidation listener over `postgres`, which runs until
    /// `shutdown`; `None` where no Verifier runs, since targets are resolved
    /// only where blocks are hosted.
    pub fn refresh_worker(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        shutdown: CancellationToken,
    ) -> Option<EngineWorker> {
        self.engine()?;
        let postgres = postgres.clone();
        let targets = self.verifier_cards();
        Some((
            "verifier_card_cache",
            Box::pin(async move { targets.watch(&postgres, shutdown).await }),
        ))
    }

    /// Settle hosted Python sandbox work and reap its workers by `deadline`;
    /// see [`HostedBlocks::shutdown`]. Returns whether everything settled,
    /// trivially when no blocks are hosted.
    pub async fn close_hosted(&self, deadline: tokio::time::Instant) -> bool {
        match self.blocks() {
            Some(blocks) => blocks.shutdown(deadline).await,
            None => true,
        }
    }
}

/// Bounds every runtime loop, lease, and drain obeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLimits {
    /// Process-wide ceiling of concurrently running claimed Verifier
    /// executions; further queued executions wait in Postgres.
    pub execution_slots: usize,
    /// Process-wide ceiling of concurrent Operator deliveries.
    pub operator_global_permits: usize,
    /// Ceiling of concurrent Operator deliveries for one tenant.
    pub operator_tenant_permits: usize,
    /// How long one claim or renewal holds a run before another process may
    /// reclaim it. The runner renews a live run's lease once a third of it
    /// has passed, so a run outlives its lease only when its process stops
    /// renewing.
    pub lease: Duration,
    /// Deadline of one engine execution; exceeding it settles `timed_out`.
    pub execution_timeout: Duration,
    /// How long shutdown waits for in-flight runs and baseline fits before
    /// releasing them.
    pub drain_grace: Duration,
    /// Idle wait between scheduler passes and between empty claim rounds.
    pub poll_interval: Duration,
    /// Wait before a crashed capability task is restarted.
    pub restart_backoff: Duration,
    /// Delivery attempts one Operator dispatch may make.
    pub operator_attempts: i32,
    /// Wall-clock budget of one Operator dispatch from its creation.
    pub operator_deadline: Duration,
    /// How long one Operator claim holds a dispatch; exceeds the attempt
    /// timeout so a live attempt settles before reclaim.
    pub operator_lease: Duration,
    /// Ceiling of one Operator delivery attempt.
    pub operator_attempt_timeout: Duration,
    /// Server backoff after the first and every later failed Operator
    /// attempt.
    pub operator_backoff: [Duration; 2],
}

impl Default for RuntimeLimits {
    /// Production bounds: 64 running Verifier executions, 16 process-wide and 4 per-tenant Operator deliveries, a ten-minute
    /// renewed lease over a five-minute execution, and a thirty-second drain.
    fn default() -> Self {
        Self {
            execution_slots: 64,
            operator_global_permits: 16,
            operator_tenant_permits: 4,
            lease: Duration::from_mins(10),
            execution_timeout: Duration::from_mins(5),
            drain_grace: Duration::from_secs(30),
            poll_interval: Duration::from_secs(1),
            restart_backoff: Duration::from_secs(1),
            operator_attempts: 3,
            operator_deadline: Duration::from_mins(5),
            operator_lease: Duration::from_secs(45),
            operator_attempt_timeout: Duration::from_secs(30),
            operator_backoff: [Duration::from_secs(30), Duration::from_mins(2)],
        }
    }
}

impl RuntimeLimits {
    /// These limits with the drain clipped to fit inside the server's own
    /// shutdown budget, leaving one second for settlement and the rest of the
    /// teardown.
    #[must_use]
    pub fn within_server_drain(mut self, server_drain: Duration) -> Self {
        self.drain_grace = self
            .drain_grace
            .min(server_drain.saturating_sub(Duration::from_secs(1)));
        self
    }

    /// Server backoff after failed Operator attempt number `attempt`
    /// (1-based): the first entry after attempt one, the second afterwards.
    #[must_use]
    pub fn operator_backoff(&self, attempt: i32) -> Duration {
        self.operator_backoff[usize::from(attempt > 1)]
    }
}

/// Test-only switch that panics one capability task at its next loop turn.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Default)]
pub struct CapabilityCrash {
    /// One armed flag per capability slot.
    armed: Arc<[AtomicBool; 4]>,
    /// Armed to panic the runner's next completion flush task that takes
    /// queued completions, dropping their replies.
    completion_flush: Arc<AtomicBool>,
    /// Armed to lose the replies of the next group commit that selects
    /// progress, after it commits.
    selection_reply: Arc<AtomicBool>,
    /// Armed to lose the replies of the next group commit that completes
    /// executions, after it commits.
    completion_reply: Arc<AtomicBool>,
}

#[cfg(any(test, feature = "test-support"))]
impl CapabilityCrash {
    /// Panic `capability`'s task at its next loop turn.
    pub fn crash_next(&self, capability: RuntimeCapability) {
        self.armed[capability.index()].store(true, Ordering::SeqCst);
    }

    /// Panic when a crash is armed for `capability`, disarming it.
    ///
    /// # Panics
    /// Panics exactly when a test armed a crash for `capability`.
    pub(crate) fn check(&self, capability: RuntimeCapability) {
        let armed = self.armed[capability.index()].swap(false, Ordering::SeqCst);
        assert!(!armed, "test-injected {} crash", capability.as_str());
    }

    /// Panic the next completion flush task that takes queued completions,
    /// so those runs get no reply and settle alone.
    pub fn crash_next_completion_flush(&self) {
        self.completion_flush.store(true, Ordering::SeqCst);
    }

    /// Panic when a completion flush crash is armed, disarming it.
    ///
    /// # Panics
    /// Panics exactly when a test armed a completion flush crash.
    pub(crate) fn check_completion_flush(&self) {
        let armed = self.completion_flush.swap(false, Ordering::SeqCst);
        assert!(!armed, "test-injected completion flush crash");
    }

    /// Lose the replies of the next group commit that selects progress, once
    /// it committed, so each of its claims must reconcile the outcome.
    pub fn lose_next_selection_reply(&self) {
        self.selection_reply.store(true, Ordering::SeqCst);
    }

    /// Whether the replies of a group commit of selections are lost,
    /// disarming it.
    pub(crate) fn loses_selection_reply(&self) -> bool {
        self.selection_reply.swap(false, Ordering::SeqCst)
    }

    /// Lose the replies of the next group commit that completes executions,
    /// once it committed, so each of its claims must settle again.
    pub fn lose_next_completion_reply(&self) {
        self.completion_reply.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::lose_next_completion_reply`] is armed and no reply was
    /// lost to it yet.
    #[must_use]
    pub fn awaits_completion_reply(&self) -> bool {
        self.completion_reply.load(Ordering::SeqCst)
    }

    /// Whether the replies of a group commit of completions are lost,
    /// disarming it.
    pub(crate) fn loses_completion_reply(&self) -> bool {
        self.completion_reply.swap(false, Ordering::SeqCst)
    }
}

/// One composed capability and the shared owner its task runs.
#[derive(Clone)]
enum Capability {
    /// The binding scheduler.
    Scheduler(Arc<VerificationScheduler>),
    /// The Verifier runner, on the engine that runs it.
    Runner(Arc<Verification>, Arc<VerifierRunner>),
    /// The Drift baseline fitter.
    Fitter(Arc<BaselineFitter>),
    /// The Operator delivery worker.
    OperatorWorker(Arc<OperatorWorker>),
}

impl Capability {
    /// The health slot this capability occupies.
    const fn slot(&self) -> RuntimeCapability {
        match self {
            Self::Scheduler(_) => RuntimeCapability::Scheduler,
            Self::Runner(..) => RuntimeCapability::Runner,
            Self::Fitter(_) => RuntimeCapability::Fitter,
            Self::OperatorWorker(_) => RuntimeCapability::OperatorWorker,
        }
    }

    /// Spawn this capability's task into `tasks`, returning its task ID.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    fn spawn(&self, tasks: &mut JoinSet<()>, stop: &CancellationToken) -> Id {
        let stop = stop.clone();
        let handle = match self {
            Self::Scheduler(scheduler) => tasks.spawn(Arc::clone(scheduler).run(stop)),
            Self::Runner(verification, runner) => {
                let (verification, runner) = (Arc::clone(verification), Arc::clone(runner));
                tasks.spawn(async move { verification.run_worker(&runner, stop).await })
            }
            Self::Fitter(fitter) => tasks.spawn(Arc::clone(fitter).run(stop)),
            Self::OperatorWorker(worker) => tasks.spawn(Arc::clone(worker).run(stop)),
        };
        handle.id()
    }
}

/// The supervised owner of every verification capability in this process.
pub struct VerificationRuntime {
    /// Composed capabilities; an absent capability is not required.
    capabilities: Vec<Capability>,
    /// Shared liveness the readiness loop reads.
    health: Arc<VerificationHealth>,
    /// Wait before restarting a crashed capability.
    restart_backoff: Duration,
}

impl VerificationRuntime {
    /// Start composing a runtime from `state`.
    #[must_use]
    pub fn builder(state: &VerificationState) -> VerificationRuntimeBuilder<'_> {
        VerificationRuntimeBuilder {
            state,
            limits: RuntimeLimits::default(),
            delivery: state.verification.delivery().clone(),
            #[cfg(any(test, feature = "test-support"))]
            publication_fault: None,
            #[cfg(any(test, feature = "test-support"))]
            engine_script: None,
            #[cfg(any(test, feature = "test-support"))]
            crash: None,
            #[cfg(any(test, feature = "test-support"))]
            operator_secrets: None,
        }
    }

    /// Whether `capability` was composed into this runtime.
    #[must_use]
    pub fn composes(&self, capability: RuntimeCapability) -> bool {
        self.capabilities
            .iter()
            .any(|composed| composed.slot() == capability)
    }

    /// Supervise every composed capability until `shutdown` is cancelled.
    ///
    /// Each capability runs as its own task. A task that returns or panics
    /// while `shutdown` is live marks its slot down (degrading health), waits
    /// the restart backoff, and is spawned again from the same owner. Once
    /// `shutdown` fires every task drains on its own terms (the runner waits
    /// for in-flight runs up to its drain grace, then releases them) and this
    /// returns after the last one exits.
    ///
    /// # Cancellation
    /// Dropping this future aborts every capability task; claimed runs keep
    /// their leases until they expire and another process reclaims them.
    pub async fn run(self, shutdown: CancellationToken) {
        let mut tasks = JoinSet::new();
        let mut slots: Vec<(Id, Capability)> = Vec::with_capacity(self.capabilities.len());
        for capability in &self.capabilities {
            slots.push((capability.spawn(&mut tasks, &shutdown), capability.clone()));
            self.health.set_up(capability.slot(), true);
        }
        while let Some(exit) = tasks.join_next_with_id().await {
            let id = match &exit {
                Ok((id, ())) => *id,
                Err(error) => error.id(),
            };
            let Some(position) = slots.iter().position(|(slot, _)| *slot == id) else {
                continue;
            };
            let (_, capability) = slots.swap_remove(position);
            self.health.set_up(capability.slot(), false);
            if shutdown.is_cancelled() {
                continue;
            }
            if let Err(error) = &exit {
                tracing::error!(capability = capability.slot().as_str(), %error, "verification capability crashed");
            } else {
                tracing::error!(
                    capability = capability.slot().as_str(),
                    "verification capability exited while the server runs"
                );
            }
            metrics::counter!(
                wyrd_server_foundation::metrics::VERIFICATION_CAPABILITY_RESTARTS_TOTAL,
                "capability" => capability.slot().as_str()
            )
            .increment(1);
            tokio::select! {
                () = shutdown.cancelled() => continue,
                () = tokio::time::sleep(self.restart_backoff) => {}
            }
            slots.push((capability.spawn(&mut tasks, &shutdown), capability.clone()));
            self.health.set_up(capability.slot(), true);
        }
    }
}

/// Composes a [`VerificationRuntime`] from server state and wiring choices.
pub struct VerificationRuntimeBuilder<'a> {
    /// Server state supplying the Wyrd Postgres owner, the operator pool,
    /// the Scribe outbox, and health.
    state: &'a VerificationState,
    /// Runtime bounds.
    limits: RuntimeLimits,
    /// Provider wire adapters Operators deliver through.
    delivery: OperatorDelivery,
    /// Test-only publication faults.
    #[cfg(any(test, feature = "test-support"))]
    publication_fault: Option<PublicationFault>,
    /// Test-only scripted engine outcomes.
    #[cfg(any(test, feature = "test-support"))]
    engine_script: Option<EngineScript>,
    /// Test-only capability crash switch.
    #[cfg(any(test, feature = "test-support"))]
    crash: Option<CapabilityCrash>,
    /// Test-only Operator credential owner standing in for the process's
    /// own, as a replica configured with other keys would hold.
    #[cfg(any(test, feature = "test-support"))]
    operator_secrets: Option<OperatorSecrets>,
}

impl VerificationRuntimeBuilder<'_> {
    /// Use `limits` instead of the production defaults.
    #[must_use]
    pub fn limits(mut self, limits: RuntimeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Deliver fixed-provider Operators to `endpoints` (mock providers).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn provider_endpoints(mut self, endpoints: ProviderEndpoints) -> Self {
        self.delivery = OperatorDelivery::new(
            self.state.settings.deployment_profile.screened_http(),
            endpoints,
        );
        self
    }

    /// Write results through `fault` wrapped around this pod's own Scribe.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn publication_fault(mut self, fault: PublicationFault) -> Self {
        self.publication_fault = Some(fault);
        self
    }

    /// Consult `script` before the real engine.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn engine_script(mut self, script: EngineScript) -> Self {
        self.engine_script = Some(script);
        self
    }

    /// Let `crash` panic capability tasks.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn crash_switch(mut self, crash: CapabilityCrash) -> Self {
        self.crash = Some(crash);
        self
    }

    /// Deliver Operators with `secrets` instead of the process's own owner.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn operator_secrets(mut self, secrets: OperatorSecrets) -> Self {
        self.operator_secrets = Some(secrets);
        self
    }

    /// Compose the runtime, or `None` when this process cannot run any
    /// capability.
    ///
    /// The scheduler and the Drift baseline fitter need the operator pool;
    /// the fitter also reads Data Card artifacts from server storage. The
    /// runner additionally needs the process's hosted Verifier blocks and its
    /// Scribe outbox to reach a Scribe, in-process or over the peer plane, and
    /// reads its inputs through the ordinary query service, local or
    /// peer-forwarded; without both it is not composed and therefore not required, so
    /// health is not degraded by an intentionally absent capability. The
    /// scheduler hands off pending `group_end` groups only where Verifier
    /// blocks are hosted, sharing the runner's `execution_slots` capacity.
    /// Every
    /// composed capability is marked required on the shared health.
    #[must_use]
    pub fn build(self) -> Option<VerificationRuntime> {
        let Some(operator) = self.state.postgres.operator_pool() else {
            tracing::warn!("verification runtime not composed: no operator pool");
            return None;
        };
        let postgres = self.state.postgres.wyrd();
        let queue = VerifierExecutionQueue::default();
        let capacity = Arc::new(Semaphore::new(self.limits.execution_slots.max(1)));
        let authority = BackgroundAuthority::new(
            self.state
                .auth
                .tenant_issuer(self.state.bifrost.scribe_outbox()),
        );
        let scheduler = VerificationScheduler::new(
            postgres.clone(),
            operator.clone(),
            queue,
            authority.clone(),
            DriftEngine::new(self.state.clone(), self.limits.execution_timeout),
            Arc::clone(&self.state.tenant_policies),
            self.limits.poll_interval,
        );
        let scheduler = match self.state.verification.blocks() {
            Some(_) => scheduler.with_groups(
                GroupPoller::new(self.state.clone(), self.limits.execution_timeout),
                Arc::clone(&capacity),
            ),
            None => scheduler,
        };
        #[cfg(any(test, feature = "test-support"))]
        let scheduler = match &self.crash {
            Some(crash) => scheduler.with_crash(crash.clone()),
            None => scheduler,
        };
        let fitter = BaselineFitter::new(
            postgres.clone(),
            operator.clone(),
            self.state.clone(),
            &self.limits,
        );
        #[cfg(any(test, feature = "test-support"))]
        let fitter = match &self.crash {
            Some(crash) => fitter.with_crash(crash.clone()),
            None => fitter,
        };
        let secrets = self.state.operator_secrets.clone();
        #[cfg(any(test, feature = "test-support"))]
        let secrets = self.operator_secrets.unwrap_or(secrets);
        let worker = OperatorWorker::new(
            postgres.clone(),
            operator.clone(),
            (
                authority,
                self.state.auth.clone(),
                Arc::clone(self.state.bifrost.scribe_outbox()),
            ),
            secrets,
            self.delivery,
            self.limits,
        );
        #[cfg(any(test, feature = "test-support"))]
        let worker = match &self.crash {
            Some(crash) => worker.with_crash(crash.clone()),
            None => worker,
        };
        let mut capabilities = vec![
            Capability::Scheduler(Arc::new(scheduler)),
            Capability::Fitter(Arc::new(fitter)),
            Capability::OperatorWorker(Arc::new(worker)),
        ];
        let outbox = Arc::clone(self.state.bifrost.scribe_outbox());
        #[cfg(any(test, feature = "test-support"))]
        let outbox = match (self.publication_fault, self.state.bifrost.scribe()) {
            (Some(fault), Some(scribe)) => {
                fault.outbox(Arc::clone(scribe.scribe()) as _, postgres.clone())
            }
            _ => outbox,
        };
        if let Some(blocks) = self.state.verification.blocks()
            && outbox.sink().reaches_scribe()
        {
            let runner = VerifierRunner::new(
                self.state.clone(),
                Arc::clone(blocks),
                operator,
                queue,
                outbox,
                capacity,
                self.limits,
            );
            #[cfg(any(test, feature = "test-support"))]
            let runner = match self.engine_script {
                Some(script) => runner.with_engine_script(script),
                None => runner,
            };
            #[cfg(any(test, feature = "test-support"))]
            let runner = match self.crash {
                Some(crash) => runner.with_crash(crash),
                None => runner,
            };
            capabilities.push(Capability::Runner(
                Arc::clone(&self.state.verification),
                Arc::new(runner),
            ));
        } else {
            tracing::warn!("Verifier runner not composed: no hosted blocks or no reachable Scribe");
        }
        let health = Arc::clone(&self.state.verification.health);
        for capability in &capabilities {
            health.require(capability.slot());
        }
        Some(VerificationRuntime {
            capabilities,
            health,
            restart_backoff: self.limits.restart_backoff,
        })
    }
}

/// Bytes `value` encodes to as JSON, pretty-printed when `pretty`, counted
/// as it streams into a sink that keeps none of them, so a caller can charge
/// an encoding before building it. A value that fails to encode counts what
/// was written before the error, which its encoder then refuses.
pub fn encoded_len(value: &impl serde::Serialize, pretty: bool) -> u64 {
    /// A sink counting the bytes written to it.
    struct Counted(
        /// Bytes written so far, saturating at `u64::MAX`.
        u64,
    );
    impl std::io::Write for Counted {
        /// Count `bytes`, saturating, and keep none of them.
        ///
        /// # Errors
        /// Never fails: every byte is accepted.
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            Ok(bytes.len())
        }
        /// Nothing is buffered, so there is nothing to flush.
        ///
        /// # Errors
        /// Never fails.
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counted = Counted(0);
    let _ = if pretty {
        serde_json::to_writer_pretty(&mut counted, value)
    } else {
        serde_json::to_writer(&mut counted, value)
    };
    counted.0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::RuntimeLimits;

    /// The default 35-second server shutdown budget leaves the runtime its full
    /// 30-second in-flight drain, while a shorter operator budget still clips
    /// it so released leases settle before teardown.
    #[test]
    fn default_server_budget_keeps_the_thirty_second_drain() {
        let server = Duration::from_secs(35);
        assert_eq!(
            RuntimeLimits::default()
                .within_server_drain(server)
                .drain_grace,
            Duration::from_secs(30)
        );
        assert_eq!(
            RuntimeLimits::default()
                .within_server_drain(Duration::from_secs(15))
                .drain_grace,
            Duration::from_secs(14)
        );
    }

    /// Production defaults retain 64 queued execution slots under a
    /// five-minute execution deadline, 16 process-wide and 4 per-tenant Operator
    /// deliveries, a 30-second drain, and Operator
    /// dispatches of three attempts, each capped at 30 seconds, retried after
    /// 30 seconds and then two minutes, inside a five-minute deadline.
    ///
    /// # Panics
    /// Panics when a default queued slot count, execution deadline, Operator
    /// delivery ceiling, drain, or dispatch retry schedule differs from its
    /// specified value.
    #[test]
    fn production_defaults_are_the_specified_ceilings() {
        let limits = RuntimeLimits::default();
        assert_eq!(
            (limits.execution_slots, limits.execution_timeout),
            (64, Duration::from_mins(5))
        );
        assert_eq!(
            (
                limits.operator_global_permits,
                limits.operator_tenant_permits
            ),
            (16, 4)
        );
        assert_eq!(limits.drain_grace, Duration::from_secs(30));
        assert_eq!(limits.operator_attempts, 3);
        assert_eq!(limits.operator_attempt_timeout, Duration::from_secs(30));
        assert_eq!(limits.operator_deadline, Duration::from_mins(5));
        assert_eq!(
            [1, 2, 3].map(|attempt| limits.operator_backoff(attempt)),
            [
                Duration::from_secs(30),
                Duration::from_mins(2),
                Duration::from_mins(2)
            ]
        );
        assert!(
            limits.operator_lease > limits.operator_attempt_timeout,
            "a live attempt settles before its lease can be reclaimed"
        );
    }
}
