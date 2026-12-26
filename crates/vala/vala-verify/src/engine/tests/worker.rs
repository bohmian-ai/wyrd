//! The engine's worker over the in-memory queue: real submissions, claims,
//! renewals and graph runs, restarted from stored values alone.

use std::collections::HashMap;

use tokio::task::JoinSet;
use vala_verify_eval::{CallValue, Checkpoints, Decisions, HostWork};
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    ApprovalReceipt, ApprovalStatus, InputDeclaration, StepStatus,
};
use wyrd_spec::verification::state::{ApprovalOccurrence, RecordedApproval};

use super::*;
use crate::state::tests::row;
use crate::{
    Claim, ClaimFacts, ClaimHost, ClaimTarget, EngineOutcome, ReadFailure, RunState, StateError,
    StateRow, approval_id,
};

/// Idle wait between empty claim rounds.
const POLL: Duration = Duration::from_secs(1);

/// How long a stopping worker waits for its running claims, longer than one
/// [`LEASE`].
const DRAIN: Duration = Duration::from_secs(45);

/// Tool calls each Agent call may make; it makes one.
const TOOL_CALLS: u32 = 5;

/// The input every execution here is submitted with, and its admission.
const INPUT: &str = r#"{ "answer": { "kind": "json", "value": 1 } }"#;

/// The engine over an in-memory queue whose process judges nothing directly.
type WorkerEngine = VerificationEngine<(), MemoryRecording, MemoryQueue>;

/// Hosted Agents that spend one tool call, record that they were called, and
/// answer with what they read.
#[derive(Default)]
struct Agents {
    /// The step and attempt of every call, in call order.
    calls: Mutex<Vec<(String, u32)>>,
    /// Whether a call never finishes.
    stall: bool,
}

impl Agents {
    /// Every call so far, in order.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn calls(&self) -> Vec<(String, u32)> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait]
impl ActionExecutor for Agents {
    /// The step's own ID and every JSON value it read.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        self.calls
            .lock()
            .expect("calls")
            .push((call.id.as_str().to_owned(), call.attempt));
        call.tool_calls.spend(TOOL_CALLS);
        if self.stall {
            std::future::pending::<()>().await;
        }
        let read: BTreeMap<_, _> = call
            .inputs
            .iter()
            .filter_map(|(name, input)| match &input.value {
                CallValue::Json(value) => Some((name, &**value)),
                _ => None,
            })
            .collect();
        Ok(ActionOutput {
            output: json!({ "by": call.id, "read": read }).into(),
            provenance: None,
        })
    }
}

/// What the in-memory host claims and runs executions with.
pub(crate) struct MemoryWorker {
    /// Where claims read and write their state and results.
    recording: MemoryRecording,
    /// The registered Cards and principals.
    cards: StateRow,
    /// The registered Verifier's spec.
    spec: Arc<VerifierSpec>,
    /// Runs every Agent step.
    agents: Arc<Agents>,
    /// Whether `sign-off` has been approved.
    approved: bool,
    /// The lost token of every running claim, by its lease token.
    held: Mutex<HashMap<uuid::Uuid, CancellationToken>>,
}

impl MemoryWorker {
    /// A worker over `recording` running [`dependent`] on `agents`, with
    /// `sign-off` decided once `approved`.
    ///
    /// # Panics
    /// Panics when the static spec does not decode.
    fn new(
        recording: &MemoryRecording,
        cards: &StateRow,
        agents: &Arc<Agents>,
        approved: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            recording: recording.clone(),
            cards: cards.clone(),
            spec: Arc::new(serde_json::from_value(dependent()).expect("Verifier spec")),
            agents: Arc::clone(agents),
            approved,
            held: Mutex::default(),
        })
    }

    /// Claim from `queue` until `stop`, one task per claim, then release a
    /// claim that committed after `stop` and drain the running ones.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, when a claim's task
    /// panicked, a late release fails, or the queue is poisoned.
    pub(super) async fn run_claims(self: &Arc<Self>, queue: &MemoryQueue, stop: CancellationToken) {
        let abandon = CancellationToken::new();
        let mut running = JoinSet::new();
        while !stop.is_cancelled() {
            if let Some((mut lease, queued)) = queue.try_claim() {
                // The commit's reply crosses to another process.
                tokio::task::yield_now().await;
                if stop.is_cancelled() {
                    MemoryQueue::release(&mut lease)
                        .await
                        .expect("a late claim releases");
                } else {
                    let work = Arc::clone(self);
                    running.spawn(work.process(lease, queued, stop.clone(), abandon.clone()));
                }
                continue;
            }
            tokio::select! {
                () = stop.cancelled() => {}
                () = tokio::time::sleep(POLL) => {}
            }
        }
        let drain = async |running: &mut JoinSet<()>| {
            while let Some(ended) = running.join_next().await {
                ended.expect("a claim ends");
            }
        };
        if tokio::time::timeout(DRAIN, drain(&mut running))
            .await
            .is_err()
        {
            abandon.cancel();
            drain(&mut running).await;
        }
    }

    /// Renew every held lease in `queue` until `stop`, cancelling a claim
    /// whose lease is gone.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, or when the held
    /// leases or the queue are poisoned.
    pub(super) async fn run_renewals(&self, queue: &MemoryQueue, stop: CancellationToken) {
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(LEASE / 3) => {}
            }
            for (token, lost) in &*self.held.lock().expect("held leases") {
                if !queue.renew(*token) {
                    lost.cancel();
                }
            }
        }
    }

    /// Drive the claimed `queued` through [`Claim::run`] while `lease` is
    /// held for renewal. A settlement that never commits leaves the
    /// execution to its lease's expiry.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, or when the held
    /// leases are poisoned.
    async fn process(
        self: Arc<Self>,
        mut lease: MemoryLease,
        queued: Queued,
        stop: CancellationToken,
        abandon: CancellationToken,
    ) {
        let lost = abandon.child_token();
        self.held
            .lock()
            .expect("held leases")
            .insert(lease.token, lost.clone());
        let (cards, claimed_at) = (&self.cards, Instant::now());
        let age = claimed_at - queued.admitted;
        let attempts = |count: u32| i32::try_from(count).unwrap_or(i32::MAX);
        let claim = Claim {
            facts: ClaimFacts {
                tenant: queued.tenant,
                execution_id: queued.execution_id,
                verifier_uid: &cards.verifier_uid,
                card_uid: &cards.card_uid,
                owner_card_uid: None,
                run_id: None,
                group_id: None,
                deployment_environment: None,
                subject: cards.attribution.sub_principal_id,
                attempt: attempts(queued.attempts),
                max_attempts: attempts(ATTEMPTS),
                exhausted: queued.attempts > ATTEMPTS,
                claimed_before: queued.leased,
                claimed_at,
                age,
                remaining: TIMEOUT.saturating_sub(age),
            },
            system: Some(cards.attribution.act_principal_id),
            target: ClaimTarget::Ready {
                target: &self.spec,
                spec: &self.spec,
                verifier: &cards.identity.verifier,
                subject: &cards.identity.subject,
            },
            lost,
            stop,
            abandon,
        };
        let host = MemoryClaim {
            worker: &self,
            execution_id: queued.execution_id,
            input: queued.admission,
        };
        if let Err(error) = claim.run(&host, &mut lease).await {
            tracing::warn!(error, "the settlement failed; the lease will expire");
        }
        self.held.lock().expect("held leases").remove(&lease.token);
    }
}

/// One claim's reads and engine over its [`MemoryWorker`].
struct MemoryClaim<'a> {
    /// The worker running the claim.
    worker: &'a MemoryWorker,
    /// The claimed execution.
    execution_id: ExecutionId,
    /// Its stored input.
    input: &'static str,
}

impl MemoryClaim<'_> {
    /// The accepted decision of `sign-off`, once approved.
    ///
    /// # Panics
    /// Panics when the static occurrence is invalid.
    fn decided(&self) -> Decisions {
        let occurrence = sign_off();
        let receipt = ApprovalReceipt {
            approval_id: approval_id(self.execution_id, &occurrence),
            status: ApprovalStatus::Approved,
            actor_id: None,
            decided_at: None,
            reason: None,
        };
        self.worker
            .approved
            .then_some(((occurrence.step, None, None), receipt))
            .into_iter()
            .collect()
    }
}

impl ClaimHost for MemoryClaim<'_> {
    type Target = Arc<VerifierSpec>;
    type Recording = MemoryRecording;
    type Queue = MemoryQueue;

    /// The worker's storage.
    fn recording(&self) -> MemoryRecording {
        self.worker.recording.clone()
    }

    /// The newest accepted revision, exactly as stored.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    fn newest_revision(
        &self,
        _system: PrincipalId,
    ) -> impl Future<Output = Result<Option<(i64, Value)>, StateError>> {
        std::future::ready(Ok(self.worker.recording.checkpoints.accepted().pop()))
    }

    /// Run the production graph over the stored input, restored from `state`.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, or when the stored
    /// input does not decode.
    async fn execute(
        &self,
        spec: &Arc<VerifierSpec>,
        _system: PrincipalId,
        state: &Arc<RunState<MemoryRecording>>,
        work: &HostWork,
        _defer_unlanded_traces: bool,
    ) -> EngineOutcome {
        let input: BTreeMap<SlotName, InputDeclaration> =
            serde_json::from_str(self.input).expect("the stored input decodes");
        let graph = VerificationGraph::new(
            Arc::clone(&self.worker.agents) as Arc<dyn ActionExecutor>,
            Arc::new(Undelegated),
            Arc::new(InMemoryTraceSource::default()),
            NonZeroUsize::MIN,
        );
        let graph = state
            .restore(graph, Arc::clone(state) as Arc<dyn Checkpoints>)
            .with_approvals(self.decided())
            .with_host_work(work.clone());
        match graph.run(Arc::clone(spec), input, state.deadline()).await {
            Ok(outcome) => EngineOutcome::Completed(outcome),
            Err(error) => EngineOutcome::classify(self.execution_id, error),
        }
    }

    /// The decision of `sign-off`, once approved.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// As [`Self::decided`].
    fn decisions(
        &self,
        _system: PrincipalId,
        _recorded: &[RecordedApproval],
    ) -> impl Future<Output = Result<Decisions, ReadFailure>> {
        std::future::ready(Ok(self.decided()))
    }

    /// The selection itself, completing by its result identity.
    fn result(
        &self,
        selected: &TerminalSelection,
        _attribution: Attribution,
    ) -> Option<(VerificationResultId, TerminalSelection)> {
        Some((selected.result_id, selected.clone()))
    }
}

/// The one approval occurrence of [`dependent`].
///
/// # Panics
/// Panics when the static step is not a task ID.
fn sign_off() -> ApprovalOccurrence {
    ApprovalOccurrence {
        step: TaskId::new("sign-off").expect("task id"),
        item: None,
        iteration: None,
        message: "Publish?".to_owned(),
    }
}

/// A Verifier whose steps each depend on the one before, with three Agent
/// steps and Agent budget for two.
fn dependent() -> Value {
    let agent = |inputs: Value| {
        json!({
            "kind": "agent",
            "agent": {
                "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
                "prompt": {
                    "provider": "openai", "model": "gpt-4o", "response_format": "verdict",
                    "messages": [{ "role": "user", "content": "Judge." }]
                }
            },
            "inputs": inputs,
        })
    };
    json!({
        "inputs": { "answer": { "type": "json" } },
        "limits": { "max_agent_invocations": 2 },
        "steps": [
            { "id": "review", "action": agent(json!({ "answer": "inputs.answer" })) },
            { "id": "sign-off", "depends_on": ["review"],
              "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "publish", "action": agent(json!({
                "review": "steps.review.output", "signed": "steps.sign-off.output.status" })) },
            { "id": "announce", "action": agent(json!({ "published": "steps.publish.output" })) }
        ],
        "requirements": [{
            "id": "published", "statement": "The review was published.",
            "check": { "kind": "assert", "path": "steps.publish.output.read.review.by",
                       "operator": "equals", "expected": "review" }
        }]
    })
}

/// Recording that answers every write at once, already holding `checkpoints`.
fn answering(checkpoints: Vec<(i64, Value)>) -> MemoryRecording {
    let recording = MemoryRecording {
        checkpoints: Arc::new(MemoryWrites {
            accepted: Mutex::new(checkpoints),
            ..MemoryWrites::default()
        }),
        ..MemoryRecording::default()
    };
    for release in [&recording.checkpoints.release, &recording.results.release] {
        release.add_permits(Semaphore::MAX_PERMITS);
    }
    recording
}

/// Submit one execution to `engine` and make its input durable.
///
/// # Panics
/// Panics when the engine has no capacity for it.
fn submit(engine: &WorkerEngine) {
    let reservation = engine.reserve_submission().expect("capacity");
    engine.submit(reservation, DataTenantId::new_v7(), INPUT, INPUT);
    engine.recording.acknowledge(INPUT);
}

/// Wait until `reached` holds.
///
/// # Panics
/// Panics when it does not within [`TIMEOUT`].
async fn until(what: &str, reached: impl Fn() -> bool) {
    let polled = async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(TIMEOUT, polled)
        .await
        .unwrap_or_else(|_| panic!("{what} is not reached"));
}

/// Run `worker` on `engine` until one execution settled, then stop it.
///
/// # Panics
/// Panics when nothing settles, or the settlement is not a completion.
async fn complete(engine: &WorkerEngine, worker: &Arc<MemoryWorker>) {
    let stop = CancellationToken::new();
    let settled = async {
        until("a settlement", || !engine.queue.settled().is_empty()).await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(worker, stop.clone()), settled);
    let settled = engine.queue.settled();
    assert!(
        matches!(settled[..], [ClaimSettlement::Complete(_)]),
        "{settled:?}"
    );
}

/// The one recorded outcome of `recording`, without its measured durations
/// and execution-specific approval ID.
///
/// # Panics
/// Panics when it did not record exactly one result, or it does not encode.
fn outcome(recording: &MemoryRecording) -> Value {
    let results = recording.results.accepted();
    let [selected] = &results[..] else {
        panic!("one result: {results:?}");
    };
    let mut outcome = serde_json::to_value(&selected.outcome).expect("the outcome encodes");
    for step in outcome["steps"].as_array_mut().expect("ordered steps") {
        step["duration_ms"] = Value::Null;
        if step["id"] == "sign-off" {
            step["output"]["approval_id"] = Value::Null;
        }
    }
    outcome
}

/// Every invocation `recording`'s newest revision counts against the
/// budgets: its step, attempt and tool calls spent, in dispatch order.
///
/// # Panics
/// Panics when nothing is stored or it does not decode.
fn spent(recording: &MemoryRecording) -> Vec<(String, u32, u32)> {
    let newest = recording.checkpoints.accepted().pop();
    let (_, state) = vala_verify_history::restore(newest).expect("the revision decodes");
    state
        .invocations
        .iter()
        .map(|record| {
            let producer = &record.producer;
            (
                producer.step_id.as_str().to_owned(),
                producer.attempt,
                record.tool_calls_spent,
            )
        })
        .collect()
}

/// A worker that dies after a step settled, before its claim did, is
/// replaced by a fresh one holding only the stored queue row and checkpoint
/// values. The fresh worker claims the same execution under its own token,
/// never repeats the settled step, dispatches the same next step as an
/// uninterrupted worker, runs out of the same Agent budget at the same step,
/// and records the same ordered outcome.
///
/// # Panics
/// Panics when live state survives the first worker, a settled step runs
/// again, a budget is replenished, or the outcome differs.
#[tokio::test(start_paused = true)]
async fn a_restart_resumes_a_dependent_graph_from_stored_values_alone() {
    let cards = row();
    let whole = (answering(Vec::new()), Arc::new(Agents::default()));
    let engine = VerificationEngine::new((), whole.0.clone(), MemoryQueue::default());
    submit(&engine);
    let worker = MemoryWorker::new(&whole.0, &cards, &whole.1, true);
    complete(&engine, &worker).await;

    let before = Arc::new(Agents::default());
    let (rows, checkpoints) = {
        let recording = answering(Vec::new());
        let queue = MemoryQueue::default();
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine);
        queue.fail_next(usize::MAX);
        let worker = MemoryWorker::new(&recording, &cards, &before, false);
        let stored = Arc::downgrade(&recording.checkpoints);
        let running =
            tokio::spawn(async move { engine.run_worker(&worker, CancellationToken::new()).await });
        until("the park that never commits", || queue.offers() > 0).await;
        running.abort();
        assert!(running.await.expect_err("aborted").is_cancelled());
        let rows = queue.executions.lock().expect("queue").queued.clone();
        let checkpoints = recording.checkpoints.accepted();
        assert_eq!(spent(&recording), [("review".to_owned(), 1, 1)]);
        drop(recording);
        until("the end of all live state", || stored.strong_count() == 0).await;
        (rows, checkpoints)
    };
    let (_, parked) = vala_verify_history::restore(checkpoints.last().cloned()).expect("decodes");
    assert!(parked.invocations[0].settlement.is_some());
    assert!(parked.terminal.is_none() && parked.failure.is_none());
    let [crashed] = &rows[..] else {
        panic!("one execution stays queued");
    };
    let (execution_id, abandoned) = (crashed.execution_id, crashed.token);
    assert!(abandoned.is_some(), "the dead worker's lease is still held");

    let (recording, after) = (answering(checkpoints), Arc::new(Agents::default()));
    let queue = MemoryQueue::default();
    queue.executions.lock().expect("queue").queued = rows;
    let engine = VerificationEngine::new((), recording.clone(), queue);
    complete(
        &engine,
        &MemoryWorker::new(&recording, &cards, &after, true),
    )
    .await;

    assert_eq!(before.calls(), [("review".to_owned(), 1)]);
    assert_eq!(after.calls(), [("publish".to_owned(), 1)]);
    assert_eq!([before.calls(), after.calls()].concat(), whole.1.calls());
    assert_eq!(spent(&recording), spent(&whole.0));
    let resumed = outcome(&recording);
    assert_eq!(resumed, outcome(&whole.0));
    let selected = &recording.results.accepted()[0].outcome;
    let announce = &selected.steps[3];
    assert_eq!(
        (announce.status, announce.attempts),
        (StepStatus::Failed, 0),
        "the two spent invocations leave no Agent budget"
    );
    assert_eq!(resumed["verdict"], "passed");
    let signed = selected.steps[1].output.as_ref().expect("a receipt");
    assert_eq!(
        signed["approval_id"],
        json!(approval_id(execution_id, &sign_off())),
        "the fresh claim keeps the execution's identity"
    );
    let revisions = recording.checkpoints.accepted();
    assert!(
        revisions
            .iter()
            .map(|(revision, _)| *revision)
            .eq(1..=i64::try_from(revisions.len()).expect("few")),
        "the fresh writer continues after the accepted revision"
    );
}

/// A stopping worker keeps renewing the lease of a claim it is still
/// draining, so no other worker can take the execution, and ends that claim
/// unsettled once its lease is taken anyway.
///
/// # Panics
/// Panics when the draining claim's lease lapses, or the worker outlives or
/// settles a claim whose lease was taken.
#[tokio::test(start_paused = true)]
async fn a_draining_worker_renews_until_its_claims_end() {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let agents = Arc::new(Agents {
        stall: true,
        ..Agents::default()
    });
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine);
    let worker = MemoryWorker::new(&recording, &row(), &agents, false);
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let running = tokio::spawn(async move { engine.run_worker(&worker, stopping).await });
    until("the running step", || !agents.calls().is_empty()).await;

    stop.cancel();
    tokio::time::sleep(LEASE * 2).await;
    assert!(
        queue.try_claim().is_none(),
        "the draining claim's lease lapsed"
    );

    queue.expire();
    let mut taken = queue.claim();
    tokio::time::timeout(LEASE, running)
        .await
        .expect("the lost claim ends the drain")
        .expect("the worker returns");
    assert!(queue.settled().is_empty(), "the lost claim settled");
    assert_eq!(
        MemoryQueue::settle(&mut taken, &ClaimSettlement::Release).await,
        Ok(Settled::Released),
        "the new claim holds the execution"
    );
}

/// A claim that commits as its worker stops is given back unexecuted,
/// spending no attempt.
///
/// # Panics
/// Panics when the late claim runs, stays held, or spends an attempt.
#[tokio::test(start_paused = true)]
async fn a_claim_committed_after_stop_is_released_by_its_worker() {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let agents = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine);
    let worker = MemoryWorker::new(&recording, &row(), &agents, true);
    let claimed = || queue.executions.lock().expect("queue").queued[0].leased;
    let stop = CancellationToken::new();
    let stopping = async {
        while !claimed() {
            tokio::task::yield_now().await;
        }
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), stopping);

    assert!(agents.calls().is_empty(), "the late claim ran");
    assert_eq!(queue.settled(), [ClaimSettlement::Release]);
    let executions = queue.executions.lock().expect("queue");
    let queued = &executions.queued[0];
    assert_eq!((queued.attempts, queued.token), (0, None));
}

/// A lease that expired before anyone reclaimed it is already lost: its token
/// can neither renew nor settle, and the execution goes to a fresh claim.
///
/// # Panics
/// Panics when the expired token still acts, or the fresh claim does not hold
/// the execution.
#[tokio::test(start_paused = true)]
async fn an_expired_unreclaimed_lease_cannot_renew_or_settle() {
    let queue = MemoryQueue::holding(INPUT);
    let mut expired = queue.claim();
    tokio::time::advance(LEASE).await;

    assert!(!queue.renew(expired.token), "the expired lease renewed");
    assert_eq!(
        MemoryQueue::settle(&mut expired, &ClaimSettlement::Release).await,
        Ok(Settled::Stale)
    );
    assert!(queue.settled().is_empty(), "the expired lease settled");

    let mut fresh = queue.claim();
    assert!(queue.renew(fresh.token), "the fresh claim holds its lease");
    assert_eq!(
        MemoryQueue::settle(&mut fresh, &ClaimSettlement::Release).await,
        Ok(Settled::Released)
    );
}
