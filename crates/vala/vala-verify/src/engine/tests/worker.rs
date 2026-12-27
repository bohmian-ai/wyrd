//! The engine's worker over the in-memory queue: real submissions, claims,
//! renewals and graph runs, restarted from stored values alone.

use std::borrow::Cow;
use std::collections::HashMap;

use tokio::task::JoinSet;
use vala_verify_agent::{
    AgentResources, AgentTool, AgentToolset, ProviderError, ProviderResponse, ToolError,
    ToolSession, WyrdGatewayCall, WyrdGatewayCaller,
};
use vala_verify_eval::{BlockClock, CallInput, Decisions, DriftChecks, EffectBound, HostWork};
use wyrd_spec::auth::{Attribution, PrincipalId, Sha256Hex};
use wyrd_spec::card::agent::{BuiltinTool, McpSelection};
use wyrd_spec::ids::{EvidenceId, SlotName};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    ApprovalReceipt, ApprovalStatus, InputDeclaration, Producer, StepStatus,
};
use wyrd_spec::verification::state::{
    ApprovalOccurrence, ControlRecord, ExecutionState, InvocationRecord, RecordedApproval,
};

use vala_verify_history::{Chain, Extent, FRAME_BYTES, Fact, Facts, Footprint};
use wyrd_runtime::resources::ByteCharge;

use super::*;
use crate::claim::{
    EXECUTION_EXHAUSTED, EXECUTION_TIMED_OUT, RUNTIME_BUSY, STATE_INCOMPATIBLE, STATE_UNAVAILABLE,
};
use crate::dispatch::tests::{Consumed, MemoryScope, sessions};
use crate::progress::ClaimRecording as _;
use crate::state::tests::{report, row};
use crate::{
    Claim, ClaimFacts, ClaimHost, ClaimTarget, Dispatcher, EngineOutcome, PublicationAcceptance,
    PublicationBudget, PublicationCall, ReadFailure, RunState, SelectedProgress, StateError,
    StateRow, approval_id,
};

/// Idle wait between empty claim rounds.
const POLL: Duration = Duration::from_secs(1);

/// How long a stopping worker waits for its running claims, longer than one
/// [`LEASE`].
const DRAIN: Duration = Duration::from_secs(45);

/// How long the provider takes to answer, in which earlier progress is
/// selected.
const ANSWER: Duration = Duration::from_secs(1);

/// The most any attempt here records unless its test says otherwise: its
/// verdict, one tool run, and the turns and Files around them.
const BOUND: EffectBound = EffectBound {
    result_bytes: 16 * 1024,
    tool_calls: 4,
    records: 16,
    record_bytes: 8 * 1024,
    evidence_bytes: 1024,
};

/// What the queue is told about every execution here; its input is in its
/// history.
const QUEUED: &str = "dependent";

/// How a claim here records and recovers its execution.
pub(crate) type Progress = SelectedProgress<MemoryRecording, MemoryLease>;

/// The engine over an in-memory queue whose process judges nothing directly.
type WorkerEngine = VerificationEngine<(), MemoryRecording, MemoryQueue>;

/// The provider and tool every Agent step reaches, counting what arrives.
///
/// Each step reads once through its tool and then judges. Every answer names
/// a digest of the request it answers, so any difference in what a step was
/// asked shows in all later work.
#[derive(Default)]
struct Agents {
    /// The [`label`] and attempt of every tool session opened, in order; a
    /// check's attempt is zero.
    calls: Mutex<Vec<(String, u32)>>,
    /// Every request the provider received, serialized, in order.
    requests: Mutex<Vec<String>>,
    /// Tool runs that reached the resource.
    reads: Arc<AtomicUsize>,
    /// Files the `publish` tool stored.
    writes: AtomicUsize,
    /// Whether the provider never answers.
    stall: bool,
    /// Whether the source of every tool was revoked.
    revoked: bool,
    /// The [`label`] whose next tool run is refused capacity, once.
    busy: Mutex<Option<&'static str>>,
    /// Steps whose attempts may record something other than [`BOUND`];
    /// `None` for one without a maximum.
    bounds: HashMap<&'static str, Option<EffectBound>>,
    /// The bytes of the source each other tool run reads beyond the supplied
    /// evidence, if it reads one.
    source: Option<usize>,
    /// Every source read so far.
    sources: Consumed,
    /// The start of every prompt the provider only answers once permitted.
    held: Option<(&'static str, Semaphore)>,
    /// Copies runs made of their admitted input.
    copies: AtomicUsize,
    /// The live state of the last claim that reached them.
    live: Mutex<Option<Arc<RunState<Progress>>>>,
}

impl Agents {
    /// A provider and tool that refuse the next tool run of `busy` capacity.
    fn refusing(busy: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            busy: Mutex::new(busy),
            ..Self::default()
        })
    }

    /// Every step attempt so far, in order.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn calls(&self) -> Vec<(String, u32)> {
        self.calls.lock().expect("calls").clone()
    }

    /// Every provider request so far, in order.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }

    /// Tool runs so far.
    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// Whether a tool run is still to be refused capacity.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn refuses(&self) -> bool {
        self.busy.lock().expect("refusal").is_some()
    }

    /// Assert nothing reached the provider or the tool.
    ///
    /// # Panics
    /// Panics when anything did.
    fn assert_idle(&self, case: &str) {
        assert_eq!(self.calls(), [], "{case}: a step started");
        assert_eq!(self.requests(), [""; 0], "{case}: the provider was called");
        assert_eq!(self.reads(), 0, "{case}: a tool ran");
        let writes = self.writes.load(Ordering::SeqCst);
        assert_eq!(writes, 0, "{case}: a File was stored");
    }
}

#[async_trait]
impl WyrdGatewayCaller for Agents {
    /// Record the request and, after [`ANSWER`], ask for one publication when
    /// it drafts and one read otherwise or, once it has the result, pass
    /// naming the request's digest, and `answer` when it was told to cite. A
    /// probe never judges: it always asks for another read.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the record is poisoned or the request does not serialize.
    async fn call(
        &self,
        call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<ProviderResponse, ProviderError> {
        let request = serde_json::to_string(call.request).expect("a request serializes");
        let digest = Sha256Hex::digest(request.as_bytes()).to_string();
        let answered = request.contains(r#""role":"tool""#) && !request.contains("Probe ");
        let citations = if request.contains("Cite ") {
            json!([{ "slot": "answer", "locator": null, "quote": "a" }])
        } else {
            json!([])
        };
        let tool = if request.contains("Draft ") {
            BuiltinTool::Publish
        } else {
            BuiltinTool::FsRead
        };
        self.requests.lock().expect("requests").push(request);
        if self.stall {
            std::future::pending::<()>().await;
        }
        if let Some((prompt, release)) = &self.held
            && self.requests().last().is_some_and(|it| it.contains(prompt))
        {
            release.acquire().await.expect("a release").forget();
        }
        tokio::time::sleep(ANSWER).await;
        let verdict = json!({ "outcome": "passed", "reason": digest, "citations": citations });
        Ok(sessions::completion(&if answered {
            json!({ "role": "assistant", "content": verdict.to_string() })
        } else {
            sessions::request(tool, &digest)
        }))
    }
}

/// What names the invocation of `producer` here: its step, and its item when
/// it fans out.
fn label(producer: &Producer) -> String {
    let step = producer.step_id.as_str();
    match producer.item_index {
        Some(item) => format!("{step}[{item}]"),
        None => step.to_owned(),
    }
}

/// The tools of one claim: its [`Agents`]' over its live state.
struct ClaimTools {
    /// What every session counts in.
    agents: Arc<Agents>,
    /// The state publications are accepted into.
    run: Arc<RunState<Progress>>,
}

#[async_trait]
impl AgentToolset for ClaimTools {
    /// Record the attempt and open a session of its one tool, unless the
    /// tool's source was revoked.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a revoked source.
    ///
    /// # Panics
    /// Panics when the call declares no single tool or the record is
    /// poisoned.
    async fn open(
        &self,
        id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        tools: &[BuiltinTool],
        _sources: &[McpSelection],
        producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let label = producer.map_or_else(|| id.as_str().to_owned(), label);
        let attempt = producer.map_or(0, |producer| producer.attempt);
        let mut calls = self.agents.calls.lock().expect("calls");
        calls.push((label.clone(), attempt));
        if self.agents.revoked {
            return Err(BlockError::Terminal {
                reason: "the tool's source was revoked".to_owned(),
            });
        }
        let &[tool] = tools else {
            panic!("one tool: {tools:?}");
        };
        Ok(sessions::session(Arc::new(ClaimTool {
            tool,
            agents: Arc::clone(&self.agents),
            run: Arc::clone(&self.run),
            label,
            producer: producer.cloned(),
        })))
    }
}

/// `tool` of one attempt: `publish` stores a File and publishes it, charging
/// each ten bytes more than the last; any other returns its arguments.
struct ClaimTool {
    /// The built-in it is.
    tool: BuiltinTool,
    /// What its runs count in.
    agents: Arc<Agents>,
    /// The state its publications are accepted into.
    run: Arc<RunState<Progress>>,
    /// The [`label`] of the invocation it serves.
    label: String,
    /// The attempt it publishes as; a check has none.
    producer: Option<Producer>,
}

#[async_trait]
impl AgentTool for ClaimTool {
    /// The built-in wire name.
    fn name(&self) -> &str {
        self.tool.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "one tool"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// As [`Self::invoke_call`], outside a provider call.
    ///
    /// # Errors
    /// As [`Self::invoke_call`].
    ///
    /// # Panics
    /// As [`Self::invoke_call`].
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        self.invoke_call("nested", args).await
    }

    /// Run once for provider call `call_id`, counted.
    ///
    /// # Errors
    /// Returns a busy refusal when this run is to be refused capacity.
    ///
    /// # Panics
    /// Panics when the refusal is poisoned, a check publishes, or the
    /// publication is not newly accepted.
    async fn invoke_call(&self, call_id: &str, args: Value) -> Result<Value, ToolError> {
        let refused = self
            .agents
            .busy
            .lock()
            .expect("refusal")
            .take_if(|busy| *busy == self.label);
        if refused.is_some() {
            return Err(ToolError::Invocation {
                detail: "no capacity".to_owned(),
                cause: Some(Box::new(BlockError::Busy {
                    reason: "no capacity".to_owned(),
                })),
            });
        }
        if self.tool != BuiltinTool::Publish {
            let read = self.agents.reads.fetch_add(1, Ordering::SeqCst);
            if let Some(length) = self.agents.source {
                let slot = SlotName::new(format!("read_{read}")).expect("slot");
                let value = json!("x".repeat(length));
                let mut sources = self.agents.sources.lock().expect("sources");
                let source = InputDeclaration::Json { value };
                sources.insert(slot, (self.producer.clone(), source));
            }
            return Ok(args);
        }
        let producer = self.producer.clone().expect("a step publishes");
        let upload = self.agents.writes.fetch_add(1, Ordering::SeqCst);
        let (publication, object) = report(producer, &format!("upload-{upload}"));
        let accepted = self.run.accept_publication(
            PublicationCall {
                publication: &publication,
                call_id,
                arguments: &Sha256Hex::digest(args.to_string().as_bytes()),
                retained_bytes: 10 * (upload as u64 + 1),
                objects: &[object],
            },
            PublicationBudget {
                max_count: 2,
                max_bytes: 30,
            },
        );
        assert_eq!(accepted, PublicationAcceptance::Accepted);
        Ok(json!({ "name": publication.name }))
    }
}

/// What the registry holds for one execution.
#[derive(Clone)]
struct Cards {
    /// The registered Cards' and principals' identities.
    row: StateRow,
    /// The registered Verifier's spec.
    spec: Arc<VerifierSpec>,
}

/// New Cards whose Verifier is `spec`.
///
/// # Panics
/// Panics when the static spec does not decode.
fn registered(spec: Value) -> Cards {
    let spec: VerifierSpec = serde_json::from_value(spec).expect("Verifier spec");
    Cards {
        row: row(),
        spec: Arc::new(spec),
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
    /// The published evidence of the deferred input `ci`, once there is any.
    ci: Option<EvidenceId>,
    /// Held by each graph while it runs.
    compute: Semaphore,
    /// The lost token of every running claim, by its lease token.
    held: Mutex<HashMap<uuid::Uuid, CancellationToken>>,
}

impl MemoryWorker {
    /// A worker over `recording` running the Verifier of `cards` on `agents`,
    /// with `sign-off` decided once `approved`.
    fn new(
        recording: &MemoryRecording,
        cards: &Cards,
        agents: &Arc<Agents>,
        approved: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            recording: recording.clone(),
            cards: cards.row.clone(),
            spec: Arc::clone(&cards.spec),
            agents: Arc::clone(agents),
            approved,
            ci: None,
            compute: Semaphore::new(1),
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

    /// What a claim taken now froze about `queued`.
    fn facts(&self, queued: &Queued) -> ClaimFacts<'_> {
        let (cards, claimed_at) = (&self.cards, Instant::now());
        let age = claimed_at - queued.admitted;
        let attempts = |count: u32| i32::try_from(count).unwrap_or(i32::MAX);
        ClaimFacts {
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
        }
    }

    /// The host of the claim that took `queued` under `lease`.
    ///
    /// # Panics
    /// Panics when the execution has no history.
    fn host(&self, lease: &MemoryLease, queued: &Queued) -> MemoryClaim<'_> {
        MemoryClaim {
            worker: self,
            execution_id: queued.execution_id,
            lease: lease.clone(),
            selected: queued.selected.expect("a recorded history"),
        }
    }

    /// Drive the claimed `queued` through [`Claim::run`] while `lease` is
    /// held for renewal. A settlement that never commits leaves the
    /// execution to its lease's expiry.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, when the held leases
    /// are poisoned, or the execution has no history.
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
        let cards = &self.cards;
        let claim = Claim {
            facts: self.facts(&queued),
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
        let host = self.host(&lease, &queued);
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
    /// The claim's access to its row.
    lease: MemoryLease,
    /// The end of the history the claim was taken with.
    selected: Pointer,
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
    type Recording = Progress;
    type Queue = MemoryQueue;

    /// The worker's storage, advanced under this claim's lease.
    fn recording(&self) -> Progress {
        let recording = self.worker.recording.clone();
        SelectedProgress::new(recording, self.lease.clone(), self.selected)
    }

    /// Every frame storage shows, once it answers.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the storage is poisoned.
    async fn stored_state(&self, _system: PrincipalId) -> Result<MemoryFrames, StateError> {
        let history = &self.worker.recording.history;
        let _answer = history.answering.acquire().await.expect("reads stay open");
        Ok(history.read())
    }

    /// Run the production dispatcher and graph over the input `state` was
    /// recovered with and the evidence of `ci`, once accepted, reaching the
    /// worker's provider and tools and holding its compute until they end.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled, when the live state
    /// is poisoned, or when the evidence is not accepted.
    async fn execute(
        &self,
        spec: &Arc<VerifierSpec>,
        _system: PrincipalId,
        state: &Arc<RunState<Progress>>,
        work: &HostWork,
        defer_unlanded_traces: bool,
    ) -> EngineOutcome {
        let _compute = self.worker.compute.acquire().await.expect("compute");
        *self.worker.agents.live.lock().expect("live state") = Some(Arc::clone(state));
        let (agents, live) = (Arc::clone(&self.worker.agents), Arc::clone(state));
        let bounds = self.worker.agents.bounds.clone();
        let consumed = Arc::clone(&self.worker.agents.sources);
        let bound = move |id: &TaskId| bounds.get(id.as_str()).copied().unwrap_or(Some(BOUND));
        let scope = MemoryScope::supplied(consumed, bound, move |resources| AgentResources {
            toolset: Arc::new(ClaimTools {
                agents: Arc::clone(&agents),
                run: Arc::clone(&live),
            }),
            gateway: Arc::clone(&agents) as Arc<dyn WyrdGatewayCaller>,
            session: Some(live.agent_session()),
            ..resources
        });
        let graph = Dispatcher::graph(
            scope,
            DriftChecks::default(),
            BlockClock::default(),
            defer_unlanded_traces,
        );
        let copy = |admission: &Admission| {
            self.worker.agents.copies.fetch_add(1, Ordering::SeqCst);
            admission.inputs.clone()
        };
        let (graph, mut input) = match state.restore_admitted(graph, copy) {
            Ok(restored) => restored,
            Err(error) => return EngineOutcome::classify(self.execution_id, error),
        };
        if let Some(evidence) = self.worker.ci {
            let ci = SlotName::new("ci").expect("slot");
            state.accept_evidence(&ci, evidence).expect("accepted");
            let value = json!("green");
            input.insert(ci, InputDeclaration::Json { value });
        }
        let graph = graph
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

/// The one approval occurrence of every Verifier here.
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

/// An Agent block asking `prompt` over `inputs`, whose one tool is `publish`
/// when it drafts and `fs.read` otherwise.
fn agent(prompt: &str, inputs: Value) -> Value {
    let drafts = prompt.starts_with("Draft ");
    json!({
        "kind": "agent",
        "agent": {
            "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
            "tool_names": [if drafts { "publish" } else { "fs.read" }],
            "prompt": {
                "provider": "openai", "model": "gpt-4o", "response_format": "verdict",
                "messages": [{ "role": "user", "content": prompt }]
            }
        },
        "inputs": inputs,
    })
}

/// The requirement that `path` equals `expected`.
fn equals(id: &str, path: &str, expected: Value) -> Value {
    json!({
        "id": id, "statement": "It holds.",
        "check": { "kind": "assert", "path": path, "operator": "equals", "expected": expected }
    })
}

/// A Verifier that schedules in every way a restart must reproduce: a fanout
/// of two equal items and another, one after the other; a speculative step
/// admitted and one discarded by the same guard; a step that guard skips; an
/// approval; a step that answers `null`; and an Agent check that is given only
/// the last step's output and cites the input it was derived from.
/// Its budget fits exactly the invocations it makes, so one counted twice
/// leaves none for the check.
fn scheduled() -> Value {
    let guard = |expected: &str| json!({ "path": "steps.guard.output.outcome", "operator": "equals", "expected": expected });
    json!({
        "inputs": { "answer": { "type": "json" } },
        "limits": { "max_agent_invocations": 8 },
        "steps": [
            { "id": "each", "retries": 1,
              "foreach": { "items": "inputs.answer", "max_items": 3, "concurrency": 1 },
              "action": agent("Weigh {{item}}.", json!({ "item": "item" })) },
            { "id": "guard", "action": agent(
                "Guard {{weighed}}.", json!({ "weighed": "steps.each.output" })) },
            { "id": "early", "speculative": true, "when": guard("passed"), "action": agent(
                "Hasten {{weighed}}.", json!({ "weighed": "steps.each.output" })) },
            { "id": "dropped", "speculative": true, "when": guard("failed"), "action": agent(
                "Waste {{weighed}}.", json!({ "weighed": "steps.each.output" })) },
            { "id": "skipped", "when": guard("failed"), "action": agent(
                "Skip {{weighed}}.", json!({ "weighed": "steps.each.output" })) },
            { "id": "sign-off", "depends_on": ["early"],
              "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "nothing", "depends_on": ["sign-off"],
              "action": { "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } } },
            { "id": "last", "action": agent("Finish {{hastened}}, {{signed}}.", json!({
                "hastened": "steps.early.output", "signed": "steps.sign-off.output.status" })) }
        ],
        "requirements": [
            equals("finished", "steps.last.output.outcome", json!("passed")),
            { "id": "empty", "statement": "It is null.",
              "check": { "kind": "assert", "path": "steps.nothing.output", "operator": "is_null" } },
            { "id": "cited", "statement": "It is cited.",
              "check": agent("Cite for {{last}}.", json!({ "last": "steps.last.output" })) }
        ]
    })
}

/// A Verifier that stops at an approval and at a deferred input, each holding
/// another step, and whose last check cites `answer`, which of all it is given
/// only the output of `review` derives from.
fn suspended() -> Value {
    json!({
        "inputs": {
            "answer": { "type": "json" }, "ci": { "type": "json", "deferred": true }
        },
        "steps": [
            { "id": "review", "action": agent(
                "Review {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "sign-off", "depends_on": ["review"],
              "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "inspect", "action": agent("Inspect {{ci}}.", json!({ "ci": "inputs.ci" })) },
            { "id": "publish", "action": agent("Publish {{inspected}}, {{signed}}.", json!({
                "inspected": "steps.inspect.output", "signed": "steps.sign-off.output.status" })) }
        ],
        "requirements": [
            equals("published", "steps.publish.output.outcome", json!("passed")),
            { "id": "cited", "statement": "It is cited.",
              "check": agent("Cite for {{reviewed}}, {{published}}.", json!({
                  "reviewed": "steps.review.output", "published": "steps.publish.output" })) }
        ]
    })
}

/// A Verifier whose first two steps each publish a File, that then waits for
/// approval and reads through a tool again.
fn publishing() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "draft", "action": agent(
                "Draft {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "append", "action": agent(
                "Draft on {{drafted}}.", json!({ "drafted": "steps.draft.output" })) },
            { "id": "sign-off", "depends_on": ["append"],
              "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "announce", "action": agent("Announce {{drafted}}, {{signed}}.", json!({
                "drafted": "steps.append.output", "signed": "steps.sign-off.output.status" })) }
        ],
        "requirements": [equals("announced", "steps.announce.output.outcome", json!("passed"))]
    })
}

/// A Verifier whose step `probe` asks for tools without end, beside `next` and
/// then `last` once `sign-off` is approved, with Agent budget for three.
fn probing(retries: u32) -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "limits": { "max_agent_invocations": 3 },
        "steps": [
            { "id": "probe", "retries": retries, "action": agent(
                "Probe {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "sign-off", "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "next", "action": agent(
                "Go on {{signed}}.", json!({ "signed": "steps.sign-off.output.status" })) },
            { "id": "last", "action": agent(
                "Finish {{next}}.", json!({ "next": "steps.next.output" })) }
        ],
        "requirements": [equals("went-on", "steps.next.output.outcome", json!("passed"))]
    })
}

/// A Verifier whose steps each depend on the one before, with three Agent
/// steps and Agent budget for two.
fn dependent() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "limits": { "max_agent_invocations": 2 },
        "steps": [
            { "id": "review", "action": agent(
                "Review {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "sign-off", "depends_on": ["review"],
              "action": { "kind": "approval", "message": "Publish?" } },
            { "id": "publish", "action": agent("Publish {{review}}, {{signed}}.", json!({
                "review": "steps.review.output", "signed": "steps.sign-off.output.status" })) },
            { "id": "announce", "action": agent(
                "Announce {{published}}.", json!({ "published": "steps.publish.output" })) }
        ],
        "requirements": [{
            "id": "published", "statement": "The review was published.",
            "check": { "kind": "assert", "path": "steps.publish.output.outcome",
                       "operator": "equals", "expected": "passed" }
        }]
    })
}

/// Recording that answers every write at once, already holding `frames`.
fn answering(frames: Vec<Frame<'static>>) -> MemoryRecording {
    let recording = MemoryRecording {
        history: Arc::new(MemoryHistory {
            frames: Mutex::new(frames),
            ..MemoryHistory::default()
        }),
        ..MemoryRecording::default()
    };
    for release in [
        &recording.history.appends.release,
        &recording.results.release,
    ] {
        release.add_permits(Semaphore::MAX_PERMITS);
    }
    recording
}

/// Submit one execution of `cards` over the three items `answer` holds to
/// `engine`, make its input durable, and return its identity.
///
/// # Panics
/// Panics when the engine has no capacity for it or the static input does
/// not decode.
fn submit(engine: &WorkerEngine, cards: &Cards) -> HistoryKey {
    submit_over(engine, cards, json!(["a", "a", { "z": 1, "b": null }]))
}

/// As [`submit`], over `answer`.
///
/// # Panics
/// As [`submit`].
fn submit_over(engine: &WorkerEngine, cards: &Cards, answer: Value) -> HistoryKey {
    let key = HistoryKey {
        tenant: DataTenantId::new_v7(),
        execution: ExecutionId::new_v7(),
    };
    let input = Admission {
        identity: cards.row.identity.clone(),
        inputs: serde_json::from_value(json!({
            "answer": { "kind": "json", "value": answer }
        }))
        .expect("the input decodes"),
    };
    let reservation = engine.reserve_submission().expect("capacity");
    engine
        .submit_history(reservation, key, &cards.spec, &input, QUEUED)
        .expect("the input is staged");
    engine.recording.history.acknowledge();
    key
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

/// Run `worker` on `engine` until `reached` holds, then stop it.
///
/// # Panics
/// As [`until`].
async fn run_until(
    engine: &WorkerEngine,
    worker: &Arc<MemoryWorker>,
    what: &str,
    reached: impl Fn() -> bool,
) {
    let stop = CancellationToken::new();
    let ended = async {
        until(what, reached).await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(worker, stop.clone()), ended);
}

/// Run `worker` on `engine` until one execution completed, then stop it.
///
/// # Panics
/// Panics when it does not complete, or anything but the refusal of capacity
/// its tool made deferred it.
async fn complete(engine: &WorkerEngine, worker: &Arc<MemoryWorker>) {
    let refuses = worker.agents.refuses();
    let completes = |settled: &[_]| matches!(settled, [.., ClaimSettlement::Complete(_)]);
    run_until(engine, worker, "the completion", || {
        completes(&engine.queue.settled())
    })
    .await;
    let settled = engine.queue.settled();
    let refused = refuses && !worker.agents.refuses();
    let deferrals = &settled[..settled.len() - 1];
    assert_eq!(deferrals.len(), usize::from(refused), "{settled:?}");
    for deferral in deferrals {
        let busy = matches!(deferral, ClaimSettlement::Requeue(Requeue::Defer(error)) if error.code == RUNTIME_BUSY);
        assert!(busy, "{settled:?}");
    }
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

/// What one invocation counts against the budgets: its attempt, the tool
/// calls spent, and whether the attempt was given back.
type Spent = (Producer, u32, bool);

/// What every one of `invocations` counts against the budgets, in dispatch
/// order.
fn spent(invocations: &[InvocationRecord]) -> Vec<Spent> {
    let spent = |record: &InvocationRecord| {
        (
            record.producer.clone(),
            record.tool_calls_spent,
            record.released,
        )
    };
    invocations.iter().map(spent).collect()
}

/// The last of `advances`, once every one of them followed the one before it
/// by one revision, from `start`.
///
/// # Panics
/// Panics when one did not, or there is none.
fn advanced(advances: &[Selection], start: Pointer) -> Pointer {
    let last = advances.iter().fold(start, |held, advance| {
        assert_eq!(
            advance.previous(),
            held,
            "a selection skipped its predecessor"
        );
        assert_eq!(advance.next().revision, held.revision + 1);
        advance.next()
    });
    assert_ne!(last, start, "nothing was selected");
    last
}

/// One execution run to its end by one worker.
struct Whole {
    /// What reached the provider and the tool.
    agents: Arc<Agents>,
    /// The recorded outcome.
    outcome: Value,
    /// What every invocation spent.
    spent: Vec<Spent>,
    /// The scheduling decisions it recorded, in order.
    controls: Vec<ControlRecord>,
    /// Selections it took.
    selections: usize,
}

/// Run one approved execution of `cards` on `agents` without interruption.
///
/// # Panics
/// Panics when it does not complete.
async fn uninterrupted(cards: &Cards, agents: Arc<Agents>) -> Whole {
    let recording = answering(Vec::new());
    let queue = MemoryQueue::default();
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let key = submit(&engine, cards);
    let input = queue.selected(key);
    complete(
        &engine,
        &MemoryWorker::new(&recording, cards, &agents, true),
    )
    .await;
    let last = advanced(&queue.advances(), input);
    let state = recording
        .history
        .inspect(key, last)
        .expect("it reads")
        .state;
    Whole {
        agents,
        outcome: outcome(&recording),
        spent: spent(&state.invocations),
        controls: state.controls,
        selections: queue.advances().len(),
    }
}

/// What outlives a worker that stopped at once: rows, bytes and what it had
/// already asked of the world.
struct Crashed {
    /// The execution.
    key: HistoryKey,
    /// The pinned input's revision.
    input: Pointer,
    /// Its queue row, still leased to the dead worker.
    row: Queued,
    /// Every durable frame.
    frames: Vec<Frame<'static>>,
    /// Every selection the dead worker made.
    advances: Vec<Selection>,
    /// What reached the provider and the tool.
    agents: Arc<Agents>,
    /// What the dead worker's last claim held in memory, never encoded;
    /// `None` when it died before its graph ran.
    live: Option<ExecutionState>,
}

impl Crashed {
    /// Run one execution of `cards` on `agents`, with `sign-off` decided once
    /// `approved`, over `recording` and `queue` until `reached`, then stop its
    /// worker at once, keep a copy of its live state and drop the original.
    ///
    /// # Panics
    /// Panics when `reached` never holds or the execution ended.
    async fn when(
        cards: &Cards,
        agents: Arc<Agents>,
        approved: bool,
        recording: MemoryRecording,
        queue: MemoryQueue,
        reached: impl Fn(&MemoryRecording, &MemoryQueue) -> bool,
    ) -> Self {
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, cards);
        let input = queue.selected(key);
        let worker = MemoryWorker::new(&recording, cards, &agents, approved);
        let running =
            tokio::spawn(async move { engine.run_worker(&worker, CancellationToken::new()).await });
        until("the interruption", || reached(&recording, &queue)).await;
        running.abort();
        assert!(running.await.expect_err("aborted").is_cancelled());
        let row = queue.executions.lock().expect("queue").queued[0].clone();
        assert!(row.token.is_some(), "the dead worker's lease is still held");
        let live = agents.live.lock().expect("live state").take();
        Self {
            key,
            input,
            row,
            frames: recording.history.frames.lock().expect("frames").clone(),
            advances: queue.advances(),
            agents,
            live: live.map(|state| state.snapshot()),
        }
    }

    /// As [`Self::when`] an unapproved execution offered its park, which
    /// never commits.
    ///
    /// # Panics
    /// As [`Self::when`], or when live state outlives the worker.
    async fn parking(cards: &Cards) -> Self {
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        queue.fail_next(usize::MAX);
        let stored = Arc::downgrade(&recording.history);
        let agents = Arc::default();
        let crashed = Self::when(cards, agents, false, recording, queue, |_, queue| {
            queue.offers() > 0
        });
        let crashed = crashed.await;
        until("the end of all live state", || stored.strong_count() == 0).await;
        crashed
    }

    /// The pair the dead worker's row holds.
    ///
    /// # Panics
    /// Panics when it holds none.
    fn selected(&self) -> Pointer {
        self.row.selected.expect("a selected revision")
    }

    /// Fresh storage and a fresh queue holding exactly the surviving bytes
    /// and row.
    ///
    /// # Panics
    /// Panics when the fresh queue is poisoned.
    fn restarted(&self) -> (MemoryRecording, MemoryQueue) {
        let queue = MemoryQueue::default();
        queue.executions.lock().expect("queue").queued = vec![self.row.clone()];
        (answering(self.frames.clone()), queue)
    }
}

/// Run a fresh worker of `cards` over `crashed`'s restored storage to the end
/// and assert it continued from the selected answer of `review`: only
/// `publish` ran and `announce` had no attempt left, and over both workers
/// requests, tool runs, spend and outcome are exactly `whole`'s.
///
/// # Panics
/// Panics when it does not complete, or anything differs.
async fn resumed(
    case: &str,
    cards: &Cards,
    whole: &Whole,
    crashed: &Crashed,
    (recording, queue): &(MemoryRecording, MemoryQueue),
) {
    queue.executions.lock().expect("queue").settled.clear();
    let after = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    complete(&engine, &MemoryWorker::new(recording, cards, &after, true)).await;

    assert_eq!(after.calls(), [("publish".to_owned(), 1)], "{case}");
    let both = |of: fn(&Agents) -> Vec<String>| [of(&crashed.agents), of(&after)].concat();
    assert_eq!(both(Agents::requests), whole.agents.requests(), "{case}");
    assert_eq!((crashed.agents.reads(), after.reads()), (1, 1), "{case}");
    let last = advanced(&queue.advances(), crashed.selected());
    let history = recording.history.inspect(crashed.key, last);
    let state = history.expect("the final history reads").state;
    assert_eq!(spent(&state.invocations), whole.spent, "{case}");
    assert_eq!(outcome(recording), whole.outcome, "{case}");
    let announce = &recording.results.accepted()[0].outcome.steps[3];
    assert_eq!(
        (announce.status, announce.attempts),
        (StepStatus::Failed, 0),
        "{case}: the two spent invocations leave no Agent budget"
    );
}

/// Run a fresh worker of `cards` until `queue` settled a claim, and assert it
/// deferred with `code`, reached no effect and left the row as it was but for
/// the lease. Returns what the claim would have reached.
///
/// # Panics
/// Panics when the claim ended otherwise, an effect ran, or progress, spend,
/// or the deadline changed.
async fn deferred(
    case: &str,
    code: &str,
    cards: &Cards,
    (recording, queue): &(MemoryRecording, MemoryQueue),
) -> Arc<Agents> {
    let row = || queue.executions.lock().expect("queue").queued[0].clone();
    let (before, settled) = (row(), queue.settled().len());
    let agents = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let worker = MemoryWorker::new(recording, cards, &agents, true);
    run_until(&engine, &worker, case, || queue.settled().len() > settled).await;

    agents.assert_idle(case);
    for settlement in &queue.settled()[settled..] {
        let ClaimSettlement::Requeue(Requeue::Defer(error)) = settlement else {
            panic!("{case}: {settlement:?}");
        };
        assert_eq!(error.code, code, "{case}");
    }
    assert_eq!(recording.history.appends.offered().len(), 0, "{case}");
    assert_eq!(recording.results.offered().len(), 0, "{case}");
    assert_eq!(queue.advances(), [], "{case}");
    let after = row();
    assert_eq!(
        after.attempts, before.attempts,
        "{case}: an attempt was spent"
    );
    assert_eq!(after.selected, before.selected, "{case}");
    assert_eq!(after.admitted, before.admitted, "{case}");
    agents
}

/// A worker that dies after the queue selected the answer of `review`, before
/// its claim settled, is replaced by a fresh one holding only the stored row
/// and bytes.
///
/// While the selected end is not visible, whether storage shows only an older
/// valid prefix or another acknowledged revision in its place, the fresh
/// worker defers: nothing reaches the provider or the tool, and no spend,
/// attempt, progress or result is recorded. Once it is visible, with the
/// approval granted and time left, the first and only calls are `publish`'s.
/// Provider requests, tool runs, spend and outcome across both workers are
/// exactly an uninterrupted worker's.
///
/// # Panics
/// Panics when live state survives the first worker, a selected answer is
/// asked for again, a budget is replenished, or the outcome differs.
#[tokio::test(start_paused = true)]
async fn a_restart_resumes_a_dependent_graph_from_stored_values_alone() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    let crashed = Crashed::parking(&cards).await;
    let (key, selected) = (crashed.key, crashed.selected());
    assert_eq!(crashed.agents.calls(), [("review".to_owned(), 1)]);
    assert_eq!(advanced(&crashed.advances, crashed.input), selected);
    let restarted = crashed.restarted();
    let recording = &restarted.0;
    let history = &recording.history;

    let answered = |pointer: Pointer| {
        let state = history.inspect(key, pointer).expect("it reads").state;
        state
            .invocations
            .iter()
            .any(|record| record.settlement.is_some())
    };
    let answer = crashed
        .advances
        .iter()
        .find(|advance| answered(advance.next()));
    let answer = answer.expect("the answer was selected");
    let before = crashed.advances.last().expect("a selection").previous();
    let chain = history.inspect(key, before).expect("it reads").chain;
    let sibling = chain.next(Facts::new(&history.ledger)).expect("it fits");
    let selected_frame = |frame: &Frame<'_>| frame.header.pointer == selected;

    history.hide(|frame| frame.header.pointer.revision >= answer.next().revision);
    assert!(answer.previous().revision > 1, "the prefix holds work");
    assert!(
        history.inspect(key, answer.previous()).is_ok(),
        "the prefix is valid"
    );
    deferred("an older prefix", STATE_UNAVAILABLE, &cards, &restarted).await;
    let sibling: Vec<_> = sibling.frames().map(Frame::into_owned).collect();
    assert_eq!(sibling[0].header.pointer.revision, selected.revision);
    history.frames.lock().expect("frames").extend(sibling);
    history.hide(selected_frame);
    deferred("only a sibling", STATE_UNAVAILABLE, &cards, &restarted).await;

    history.hide(|_| false);
    resumed("visible again", &cards, &whole, &crashed, &restarted).await;
    assert_eq!(whole.agents.requests().len(), 4, "two per Agent step");
    assert_eq!(whole.agents.reads(), 2);
    assert_eq!(whole.outcome["verdict"], "passed");
    let outcome = &recording.results.accepted()[0].outcome;
    let signed = outcome.steps[1].output.as_ref().expect("a receipt");
    assert_eq!(
        signed["approval_id"],
        json!(approval_id(key.execution, &sign_off())),
        "the fresh claim keeps the execution's identity"
    );
}

/// A worker may die at any selection of an execution: before its batch is
/// acknowledged, after that but before it is selected, or right after. The
/// fresh worker resumes exactly the pair the row holds. It never asks again
/// for an answer that pair holds, may repeat one it does not under the next
/// attempt, keeps what was spent, given back and scheduled, and settles once.
/// From a pair that holds no unanswered attempt it asks exactly what an
/// uninterrupted worker still would, in its order and within its budgets,
/// also once a refused attempt was given back and made again.
///
/// # Panics
/// Panics when progress settles before it is selected, a selected answer is
/// asked for again, spend or a scheduling decision is lost, or an unselected
/// batch is continued.
#[tokio::test(start_paused = true)]
async fn any_interruption_resumes_the_selected_pair() {
    for (spec, busy) in [(dependent(), None), (scheduled(), Some("each[1]"))] {
        let cards = registered(spec);
        let whole = uninterrupted(&cards, Agents::refusing(busy)).await;
        assert!(whole.selections > 4, "{} selections", whole.selections);
        let given_back = |spent: &&Spent| spent.2;
        assert_eq!(
            whole.spent.iter().filter(given_back).count(),
            usize::from(busy.is_some())
        );
        let mut halfway = 0;
        for cut in 1..=whole.selections {
            for (point, delivery) in [
                ("unacknowledged", None),
                ("unselected", Some(Delivery::Stalls)),
                ("selected", Some(Delivery::AppliedThenStalls)),
            ] {
                let case = format!("{point} at {cut}, refusing {busy:?}");
                let held = interrupted(&case, &cards, &whole, busy, cut, delivery).await;
                let answered = held.invocations.iter().any(|it| it.settlement.is_some());
                halfway += usize::from(answered && held.terminal.is_none());
            }
        }
        assert!(halfway > 0, "no pair held an answer and unfinished work");
    }
}

/// Stop the worker of one execution of `cards` at its selection `cut`, as
/// `delivery` leaves it, or before that batch is acknowledged without one;
/// run a fresh worker to the end; and return the state it resumed. Either
/// worker is refused capacity by `busy` when no given-back attempt shows it
/// already was.
///
/// # Panics
/// As [`any_interruption_resumes_the_selected_pair`].
async fn interrupted(
    case: &str,
    cards: &Cards,
    whole: &Whole,
    busy: Option<&'static str>,
    cut: usize,
    delivery: Option<Delivery>,
) -> ExecutionState {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let answered = std::iter::repeat_n(Delivery::Answered, cut - 1);
    if delivery.is_none() {
        let release = &recording.history.appends.release;
        release.forget_permits(Semaphore::MAX_PERMITS);
        release.add_permits(cut - 1);
    }
    queue.deliver_next(answered.chain(delivery));
    let agents = Agents::refusing(busy);
    let reached = |recording: &MemoryRecording, queue: &MemoryQueue| {
        let settled = queue.settled();
        let deferrals = settled
            .iter()
            .filter(|ended| matches!(ended, ClaimSettlement::Requeue(Requeue::Defer(_))));
        assert_eq!(
            queue.offers(),
            deferrals.count(),
            "{case}: an ending outran its progress"
        );
        recording.history.appends.offered().len() == cut && queue.delivered()
    };
    let crashed = Crashed::when(cards, agents, true, recording, queue, reached).await;
    let selections = cut - usize::from(delivery != Some(Delivery::AppliedThenStalls));
    assert_eq!(crashed.advances.len(), selections, "{case}");
    if selections > 0 {
        let last = advanced(&crashed.advances, crashed.input);
        assert_eq!(last, crashed.selected(), "{case}");
    }

    let restarted = crashed.restarted();
    let (recording, queue) = &restarted;
    let selected = crashed.selected();
    let held = recording.history.inspect(crashed.key, selected);
    let held = held.expect("the selected history reads").state;
    let refused = held.invocations.iter().any(|record| record.released);
    let after = Agents::refusing(busy.filter(|_| !refused));
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    complete(&engine, &MemoryWorker::new(recording, cards, &after, true)).await;

    let settled = |record: &&InvocationRecord| record.settlement.is_some();
    for (asked, attempt) in after.calls() {
        let same = |record: &&InvocationRecord| label(&record.producer) == asked;
        let mut earlier = held.invocations.iter().filter(same);
        assert!(
            !earlier.clone().any(|record| settled(&record)),
            "{case}: {asked} was answered"
        );
        let spent = earlier.rfind(|record| !record.released);
        let next = spent.map_or(1, |record| record.producer.attempt + 1);
        // A check's attempt is not told to its tools.
        assert!(attempt == 0 || attempt == next, "{case}: {asked} {attempt}");
    }
    let clean = held
        .invocations
        .iter()
        .all(|record| settled(&record) || record.released);
    if clean {
        let whole_calls = whole.agents.calls();
        let is_agent = |record: &&InvocationRecord| {
            let label = label(&record.producer);
            whole_calls.iter().any(|(called, _)| *called == label)
        };
        // An answered invocation asked twice, a refused one only for its tool.
        let made: Vec<_> = held.invocations.iter().filter(is_agent).collect();
        let asked: usize = made.iter().map(|it| 2 - usize::from(it.released)).sum();
        assert_eq!(after.calls(), whole_calls[made.len()..], "{case}");
        assert_eq!(after.requests(), whole.agents.requests()[asked..], "{case}");
        assert_eq!(outcome(recording), whole.outcome, "{case}");
    }
    if held.terminal.is_some() {
        after.assert_idle(case);
        assert_eq!(queue.advances(), [], "{case}: a decision was made twice");
        return held;
    }
    let last = advanced(&queue.advances(), selected);
    let finally = recording.history.inspect(crashed.key, last);
    let finally = finally.expect("the final history reads").state;
    assert!(
        finally.invocations.len() >= held.invocations.len(),
        "{case}"
    );
    for (then, now) in held.invocations.iter().zip(&finally.invocations) {
        if settled(&then) || then.released {
            assert_eq!(then, now, "{case}");
        }
        assert_eq!(then.producer, now.producer, "{case}");
        assert_eq!(now.tool_calls_spent, then.tool_calls_spent, "{case}");
    }
    assert!(finally.controls.starts_with(&held.controls), "{case}");
    if clean {
        assert_eq!(spent(&finally.invocations), whole.spent, "{case}");
        assert_eq!(finally.controls, whole.controls, "{case}");
    }
    held
}

/// An attempt cut off after two of its three tool calls leaves its successor
/// exactly what was left. With a retry, that is the second attempt, one tool
/// call and a refusal of the next, and of the three Agent invocations one for
/// `next` and none for `last`. Without one, the step fails unasked and `last`
/// gets the invocation it did not make.
///
/// # Panics
/// Panics when a retry is skipped or added, a tool call is given back or
/// taken, or the Agent budget forgets or repeats the interrupted attempt.
#[tokio::test(start_paused = true)]
async fn an_interrupted_attempt_leaves_exactly_what_it_did_not_spend() {
    for retries in [1, 0] {
        let case = &format!("retries: {retries}");
        let cards = registered(probing(retries));
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents: Arc<Agents> = Arc::default();
        let asked = Arc::clone(&agents);
        // Its third request is still unanswered, a second after its spend.
        let crashed = Crashed::when(&cards, agents, false, recording, queue, |_, _| {
            asked.requests().len() == 3
        })
        .await;
        assert_eq!(crashed.agents.calls(), [("probe".to_owned(), 1)], "{case}");
        assert_eq!(crashed.agents.reads(), 2, "{case}");
        let (recording, queue) = crashed.restarted();
        let selected = |pointer| {
            let history = recording.history.inspect(crashed.key, pointer);
            history.expect("the selected history reads").state
        };
        let probe = |attempt, spent| {
            let step = TaskId::new("probe").expect("task id");
            (Producer::plain(&step, attempt), spent, false)
        };
        let held = selected(crashed.selected()).invocations;
        assert_eq!(held.iter().filter(|it| it.settlement.is_some()).count(), 0);
        let probes = |invocations: &[InvocationRecord]| {
            let mut spent = spent(invocations);
            spent.retain(|spent| spent.0.step_id.as_str() == "probe");
            spent
        };
        assert_eq!(probes(&held), [probe(1, 2)], "{case}");

        let after = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let worker = MemoryWorker::new(&recording, &cards, &after, true);
        complete(&engine, &worker).await;

        let mut calls = after.calls();
        calls.sort();
        let requests = after.requests();
        let probed = requests.iter().filter(|it| it.contains("Probe ")).count();
        let finally = selected(advanced(&queue.advances(), crashed.selected()));
        let outcome = &recording.results.accepted()[0].outcome;
        let step = |id: &str| {
            let step = outcome.steps.iter().find(|step| step.id.as_str() == id);
            let step = step.expect("a step");
            let reason = step.reason.clone().unwrap_or_default();
            (step.status, step.attempts, reason)
        };
        let called = |step: &str, attempt| (step.to_owned(), attempt);
        assert_eq!(step("next").0, StepStatus::Succeeded, "{case}");
        let (status, attempts, reason) = step("probe");
        let last = step("last");
        assert_eq!(status, StepStatus::Failed, "{case}");
        // `next`, and `last` when it runs, read once and ask twice.
        assert_eq!((after.reads(), requests.len()), (2, 4), "{case}");
        if retries == 1 {
            assert_eq!(calls, [called("next", 1), called("probe", 2)], "{case}");
            assert_eq!((attempts, probed), (2, 2), "{case}");
            let refused = "WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED";
            assert!(reason.starts_with(refused), "{case}: {reason}");
            assert_eq!(probes(&finally.invocations), [probe(1, 2), probe(2, 3)]);
            assert_eq!((last.0, last.1), (StepStatus::Failed, 0), "{case}");
            assert!(last.2.contains("max_agent_invocations"), "{}", last.2);
        } else {
            assert_eq!(calls, [called("last", 1), called("next", 1)], "{case}");
            assert_eq!((attempts, probed), (1, 0), "{case}");
            assert!(reason.contains("interrupted"), "{case}: {reason}");
            assert_eq!(probes(&finally.invocations), [probe(1, 2)], "{case}");
            assert_eq!(last.0, StepStatus::Succeeded, "{case}");
        }
    }
}

/// Inspection and recovery of one stored history agree: a read that fails,
/// wherever it does and even after its last frame, gives neither a history
/// nor keeps any of its bytes, and once it succeeds both hold the same state.
///
/// # Panics
/// Panics when either uses an interrupted read, keeps memory for it, or reads
/// another history than the other.
#[tokio::test(start_paused = true)]
async fn inspection_and_recovery_refuse_the_same_interrupted_reads() {
    let cards = registered(dependent());
    let crashed = Crashed::parking(&cards).await;
    let (key, selected) = (crashed.key, crashed.selected());
    let (recording, queue) = crashed.restarted();
    let history = &recording.history;
    tokio::time::advance(LEASE).await;
    let (lease, queued) = queue.try_claim().expect("the lease expired");
    let worker = MemoryWorker::new(&recording, &cards, &Arc::default(), true);
    let host = worker.host(&lease, &queued);
    let identity = &cards.row.identity;
    let recover = async || {
        let facts = worker.facts(&queued);
        let system = cards.row.attribution.act_principal_id;
        let cards = Some((&identity.verifier, &identity.subject));
        host.recording().recover(&host, &facts, system, cards).await
    };

    history.interrupted.store(true, Ordering::SeqCst);
    for oldest in 0..=selected.revision + 1 {
        history.hide(|frame| frame.header.pointer.revision < oldest);
        let inspected = history.inspect(key, selected).map(|_| ());
        let recovered = recover().await.map(|_| ());
        for (reader, read) in [("inspection", inspected), ("recovery", recovered)] {
            assert!(
                matches!(&read, Err(StateError::Unavailable(why)) if why == "interrupted"),
                "{reader} interrupted at {oldest}: {read:?}"
            );
        }
        assert_eq!(history.ledger.used(), 0, "a partial read is kept");
    }

    history.interrupted.store(false, Ordering::SeqCst);
    history.hide(|_| false);
    let inspected = history.inspect(key, selected).expect("it reads");
    let recovered = recover().await.expect("it recovers");
    assert_eq!(recovered.state, inspected.state);
    assert_eq!(recovered.origin, inspected.admission);
    assert_eq!(recovered.position.selected(), selected);
    assert_eq!(inspected.chain.selected(), selected);
}

/// What a test does to the stored history that `selected` ends before a claim
/// reads it, returning the memory it takes from the process.
type Fault = fn(history: &MemoryHistory, selected: Pointer) -> Option<ByteCharge>;

/// Every way a selected history can be unusable, and the code it defers with.
///
/// # Panics
/// A fault panics when the storage is poisoned or the selected frame is
/// absent.
fn faults() -> [(&'static str, &'static str, Fault); 6] {
    /// A changed copy of the frame `selected` ends in.
    fn changed(
        frames: &[Frame<'static>],
        selected: Pointer,
        change: impl FnOnce(&mut Frame<'static>),
    ) -> Frame<'static> {
        let mut own = frames.iter();
        let own = own.rfind(|frame| frame.header.pointer == selected);
        let mut frame = own.expect("the selected frame").clone();
        change(&mut frame);
        frame
    }
    [
        ("no input", STATE_UNAVAILABLE, |history, _| {
            history.hide(|frame| frame.header.parent.is_none());
            None
        }),
        (
            "no middle revision",
            STATE_UNAVAILABLE,
            |history, selected| {
                history.hide(|frame| frame.header.pointer.revision == selected.revision - 1);
                None
            },
        ),
        (
            "a read that fails after its last frame",
            STATE_UNAVAILABLE,
            |history, _| {
                history.interrupted.store(true, Ordering::SeqCst);
                None
            },
        ),
        (
            "a conflicting copy",
            STATE_UNAVAILABLE,
            |history, selected| {
                let mut frames = history.frames.lock().expect("frames");
                let conflicting = changed(&frames, selected, |frame| frame.bytes.to_mut()[9] ^= 1);
                frames.push(conflicting);
                None
            },
        ),
        ("a newer format", STATE_INCOMPATIBLE, |history, selected| {
            let mut frames = history.frames.lock().expect("frames");
            let newer = changed(&frames, selected, |frame| frame.header.format += 1);
            frames.retain(|frame| frame.header.pointer != selected);
            frames.push(newer);
            None
        }),
        ("memory pressure", RUNTIME_BUSY, |history, _| {
            Some(history.ledger.charge_infallible(u64::MAX - 64))
        }),
    ]
}

/// A selected history that cannot be verified lets nothing run: it defers
/// under the code its cause has, on the final attempt, with time left and
/// past the deadline alike. Restoring the original bytes while time remains
/// lets the same claim path continue from the selected answer; restoring them
/// later times the execution out without a call. A healthy execution beside
/// it completes.
///
/// # Panics
/// Panics when an unusable history has an effect, spends an attempt, extends
/// the deadline, blocks its peer, or does not recover.
#[tokio::test(start_paused = true)]
async fn an_unusable_history_defers_until_its_bytes_return() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    for (case, code, fault) in faults() {
        for expires in [false, true] {
            let case = &format!("{case}, expires: {expires}");
            let crashed = Crashed::parking(&cards).await;
            let mut restarted = crashed.restarted();
            restarted.1.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS - 1;
            let pressure = fault(&restarted.0.history, crashed.selected());
            deferred(case, code, &cards, &restarted).await;
            assert!(
                crashed.row.admitted.elapsed() < TIMEOUT,
                "{case}: no time remained at the first deferral"
            );
            if expires {
                tokio::time::advance(TIMEOUT).await;
                deferred(case, code, &cards, &restarted).await;
            }

            // Nothing but the original bytes returns.
            drop(pressure);
            restarted.0 = answering(crashed.frames.clone());
            if !expires {
                resumed(case, &cards, &whole, &crashed, &restarted).await;
                continue;
            }
            let (recording, queue) = &restarted;
            queue.executions.lock().expect("queue").settled.clear();
            let agents = Arc::new(Agents::default());
            let engine = VerificationEngine::new((), recording.clone(), queue.clone());
            let worker = MemoryWorker::new(recording, &cards, &agents, true);
            run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;
            agents.assert_idle(case);
            assert_eq!(recording.results.offered().len(), 0, "{case}");
            let settled = queue.settled();
            let [ClaimSettlement::Terminate(status, _)] = &settled[..] else {
                panic!("{case}: {settled:?}");
            };
            assert_eq!(*status, VerificationExecutionStatus::TimedOut, "{case}");
        }
    }

    let crashed = Crashed::parking(&cards).await;
    let selected = crashed.selected();
    let (recording, queue) = crashed.restarted();
    recording
        .history
        .hide(|frame| frame.header.pointer == selected);
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine, &cards);
    let agents = Arc::new(Agents::default());
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
    let stop = CancellationToken::new();
    let ended = async {
        until("the healthy peer", || {
            !recording.results.accepted().is_empty()
        })
        .await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), ended);
    assert_eq!(recording.results.accepted().len(), 1);
    let steps = ["review", "publish"].map(|step| (step.to_owned(), 1));
    assert_eq!(agents.calls(), steps, "only the healthy peer ran");
}

/// An execution cancelled while its selected history is unusable stays
/// cancelled, whether its claim is offering the deferral or still reading:
/// once every original byte is back, nothing dispatches, judges, advances or
/// settles it.
///
/// # Panics
/// Panics when the cancelled execution runs, changes or settles.
#[tokio::test(start_paused = true)]
async fn cancellation_outlasts_an_unusable_history() {
    let cards = registered(dependent());
    for reading in [false, true] {
        let case = if reading { "reading" } else { "deferring" };
        let crashed = Crashed::parking(&cards).await;
        let (recording, queue) = crashed.restarted();
        let history = &recording.history;
        if reading {
            history.answering.forget_permits(Semaphore::MAX_PERMITS);
        } else {
            history.hide(|frame| frame.header.parent.is_none());
            queue.fail_next(usize::MAX);
        }
        let agents = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let cancelled = async {
            until(case, || {
                !worker.held.lock().expect("held leases").is_empty()
            })
            .await;
            tokio::time::sleep(POLL).await;
            assert_eq!(queue.offers() > 0, !reading, "{case}");
            queue.cancel(crashed.key);
            // The renewal finds the lease gone before the bytes return.
            tokio::time::sleep(LEASE).await;
            queue.fail_next(0);
            history.hide(|_| false);
            if reading {
                history.answering.add_permits(Semaphore::MAX_PERMITS);
            }
            tokio::time::sleep(LEASE * 2).await;
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), cancelled);

        assert!(crashed.row.admitted.elapsed() < TIMEOUT, "{case}: expired");
        agents.assert_idle(case);
        assert_eq!(history.appends.offered().len(), 0, "{case}");
        assert_eq!(recording.results.offered().len(), 0, "{case}");
        assert_eq!(queue.advances(), [], "{case}");
        assert_eq!(queue.settled(), [], "{case}");
        let kept = queue.executions.lock().expect("queue").queued[0].clone();
        assert!(kept.cancelled, "{case}");
        assert_eq!(kept.selected, crashed.row.selected, "{case}");
    }
}

/// A verified history continues only for the Verifier and subject it was
/// admitted for. A claim of the same execution that would run either other
/// Card defers with nothing dispatched, recorded or decided, and one naming
/// the admitted Cards then continues normally.
///
/// # Panics
/// Panics when another Card runs, advances or ends the execution, or the
/// admitted ones do not continue it.
#[tokio::test(start_paused = true)]
async fn a_history_continues_only_for_the_cards_it_was_admitted_for() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    let crashed = Crashed::parking(&cards).await;
    let restarted = crashed.restarted();
    let mut verifier = cards.clone();
    verifier.row.identity.verifier = reference("Verifier");
    let mut subject = cards.clone();
    subject.row.identity.subject = reference("Service");
    for (case, other) in [("another Verifier", verifier), ("another subject", subject)] {
        assert_ne!(other.row.identity, cards.row.identity, "{case}");
        deferred(case, STATE_UNAVAILABLE, &other, &restarted).await;
    }
    resumed("the admitted Cards", &cards, &whole, &crashed, &restarted).await;
}

/// A claim of a spent execution whose history cannot be read keeps its lease
/// rather than ending the execution falsely, and one that can read it ends it
/// without a call.
///
/// # Panics
/// Panics when the unreadable execution settles, or the readable one runs.
#[tokio::test(start_paused = true)]
async fn an_exhausted_claim_waits_for_its_history() {
    let cards = registered(dependent());
    let crashed = Crashed::parking(&cards).await;
    let (recording, queue) = crashed.restarted();
    queue.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS;
    recording.history.interrupted.store(true, Ordering::SeqCst);
    let agents = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
    let stop = CancellationToken::new();
    let ended = async {
        tokio::time::sleep(LEASE * 3).await;
        assert_eq!(queue.offers(), 0, "the unreadable execution settled");
        recording.history.interrupted.store(false, Ordering::SeqCst);
        until("the end", || !queue.settled().is_empty()).await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), ended);
    agents.assert_idle("exhausted");
    let settled = queue.settled();
    assert!(
        matches!(
            settled[..],
            [ClaimSettlement::Terminate(
                VerificationExecutionStatus::Errored,
                _
            )]
        ),
        "{settled:?}"
    );
}

/// An execution suspended on an approval and a deferred input wakes in a
/// fresh worker only for what arrived. Until something does, another claim
/// changes nothing; the evidence ends exactly its own wait and keeps its
/// identity; and the approval keeps the one issued when it was first reached.
/// No step is asked twice, and what the first worker's step was derived from
/// can still be cited in the last.
///
/// # Panics
/// Panics when a wait returns or is lost, an identity changes, or a step is
/// repeated or never woken.
#[tokio::test(start_paused = true)]
async fn a_suspended_execution_wakes_only_for_what_arrived() {
    let (cards, ci) = (registered(suspended()), EvidenceId::new_v7());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let key = submit(&engine, &cards);
    let approval = json!(approval_id(key.execution, &sign_off()));
    let mut stored = (recording, queue);
    let mut before: Option<ExecutionState> = None;
    for (case, evidence, approved, called) in [
        ("first", None, false, &[("review", 1)][..]),
        ("nothing arrived", None, false, &[]),
        ("the evidence arrived", Some(ci), false, &[("inspect", 1)]),
        ("nothing else arrived", Some(ci), false, &[]),
        (
            "the approval arrived",
            Some(ci),
            true,
            &[("publish", 1), ("cited", 0)],
        ),
    ] {
        let row = stored.1.executions.lock().expect("queue").queued[0].clone();
        let frames = stored.0.history.frames.lock().expect("frames").clone();
        stored = (answering(frames), MemoryQueue::default());
        let (recording, queue) = &stored;
        queue.executions.lock().expect("queue").queued = vec![row];
        let start = queue.selected(key);
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let agents = Arc::new(Agents::default());
        let mut worker = MemoryWorker::new(recording, &cards, &agents, approved);
        Arc::get_mut(&mut worker).expect("not shared yet").ci = evidence;
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        let calls: Vec<_> = called
            .iter()
            .map(|(asked, attempt)| ((*asked).to_owned(), *attempt))
            .collect();
        assert_eq!(agents.calls(), calls, "{case}");
        let advances = queue.advances();
        let selected = advances.last().map_or(start, Selection::next);
        let state = recording.history.inspect(key, selected);
        let state = state.expect("the selected history reads").state;
        assert_eq!(state.approvals.len(), 1, "{case}");
        assert_eq!(json!(state.approvals[0].approval_id), approval, "{case}");
        assert_eq!(
            state.evidence.values().copied().collect::<Vec<_>>(),
            evidence.into_iter().collect::<Vec<_>>(),
            "{case}"
        );
        let waits = usize::from(evidence.is_none());
        assert_eq!(
            (state.waiting.len(), state.input_waits.len()),
            (waits, waits),
            "{case}"
        );
        if called.is_empty() {
            assert_eq!(Some(&state), before.as_ref(), "{case}");
            assert_eq!(advances, [], "{case}");
        }
        let settled = queue.settled();
        let parked = matches!(settled[0], ClaimSettlement::Requeue(Requeue::Park(_)));
        assert_eq!(parked, !approved, "{case}: {settled:?}");
        before = Some(state);
    }
    let outcome = &stored.0.results.accepted()[0].outcome;
    assert_eq!(
        outcome.verdict,
        wyrd_spec::verification::VerificationVerdict::Passed
    );
    let signed = outcome.steps.iter().find(|it| it.id == sign_off().step);
    let signed = signed.and_then(|step| step.output.as_ref());
    let signed = signed.expect("a receipt");
    assert_eq!(signed["approval_id"], approval);
    // `review` settled four workers ago; only its restored sources reach
    // `answer`.
    let cited = &outcome.requirements[1].result;
    let slots: Vec<_> = cited.citations.iter().map(|it| it.slot.as_str()).collect();
    assert_eq!(slots, ["answer"], "{:?}", cited.rejected_citations);
}

/// The Files a dead worker published are its execution's for good: the fresh
/// worker stores nothing and does not ask for a draft again, and each receipt
/// keeps the producer, order, call, charge and exact File it had in memory. When the
/// source of its tools was revoked meanwhile, the next step's call is refused
/// before anything upstream is asked and the receipts are still untouched.
///
/// # Panics
/// Panics when a draft is repeated, a File is stored again, a receipt
/// changes, or a revoked source is reached.
#[tokio::test(start_paused = true)]
async fn a_publication_outlives_its_worker_and_its_source() {
    let cards = registered(publishing());
    let crashed = Crashed::parking(&cards).await;
    assert_eq!(crashed.agents.writes.load(Ordering::SeqCst), 2);
    let live = crashed.live.as_ref().expect("live state");
    let original = &live.publications;
    assert_eq!(original.len(), 2);
    assert!(original[0].sequence < original[1].sequence);
    for (accepted, (step, upload, charge)) in original
        .iter()
        .zip([("draft", "upload-0", 10), ("append", "upload-1", 20)])
    {
        let producer = Producer::plain(&TaskId::new(step).expect("task id"), 1);
        let (publication, object) = report(producer, upload);
        assert_eq!(accepted.publication, publication, "{step}");
        assert_eq!(accepted.objects, [object], "{step}");
        assert_eq!(accepted.retained_bytes, charge, "{step}");
        assert_eq!(accepted.call_id, "call", "{step}");
    }
    for revoked in [false, true] {
        let case = &format!("revoked: {revoked}");
        let (recording, queue) = crashed.restarted();
        let selected = |pointer| {
            let history = recording.history.inspect(crashed.key, pointer);
            history.expect("the selected history reads").state
        };
        let held = selected(crashed.selected()).publications;
        assert_eq!(held, *original, "{case}");

        let after = Arc::new(Agents {
            revoked,
            ..Agents::default()
        });
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        complete(
            &engine,
            &MemoryWorker::new(&recording, &cards, &after, true),
        )
        .await;
        assert_eq!(after.calls(), [("announce".to_owned(), 1)], "{case}");
        assert_eq!(after.writes.load(Ordering::SeqCst), 0, "{case}");
        let upstream = (after.requests().len(), after.reads());
        assert_eq!(upstream, if revoked { (0, 0) } else { (2, 1) }, "{case}");
        let finally = selected(advanced(&queue.advances(), crashed.selected()));
        assert_eq!(finally.publications, *original, "{case}");
        let announced = &recording.results.accepted()[0].outcome.steps[3];
        assert_eq!(announced.status == StepStatus::Failed, revoked, "{case}");
    }
}

/// A decision selected before its worker died is delivered as it was made,
/// bit for bit, by a claim with no time and no attempt left whose Verifier
/// now reads otherwise: nothing is evaluated, asked or recorded again, and an
/// inspection reads the same value.
///
/// # Panics
/// Panics when any part of the decision changes, an omission becomes a
/// `null` or the reverse, or anything runs.
#[tokio::test(start_paused = true)]
async fn a_selected_decision_is_delivered_exactly_as_it_was_made() {
    let mut cards = registered(scheduled());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let live = recording.clone();
    live.results.release.forget_permits(Semaphore::MAX_PERMITS);
    let agents = Arc::default();
    let crashed = Crashed::when(
        &cards,
        agents,
        true,
        recording,
        queue,
        |recording, queue| {
            assert_eq!(queue.offers(), 0, "the claim settled");
            !recording.results.offered().is_empty()
        },
    )
    .await;
    // The value the dead worker held, which no decoder has seen.
    let [original] = &live.results.offered()[..] else {
        panic!("one decision");
    };
    let outcome = &original.outcome;
    let step = |id: &str| outcome.steps.iter().find(|step| step.id.as_str() == id);
    let step = |id| step(id).expect("a step");
    assert_eq!(step("skipped").status, StepStatus::Skipped);
    assert_eq!(step("skipped").output, None);
    assert_eq!(step("nothing").output, Some(Value::Null));
    assert!(step("last").provenance.is_some());
    assert!(!step("last").tool_calls.is_empty());
    let approval = json!(approval_id(crashed.key.execution, &sign_off()));
    let signed = step("sign-off").output.as_ref().expect("a receipt");
    assert_eq!(signed["approval_id"], approval);
    assert_eq!(outcome.requirements[1].result.actual, Some(Value::Null));
    assert_eq!(outcome.requirements[2].result.citations.len(), 1);

    cards.spec = registered(answer_is_one()).spec;
    let (recording, queue) = crashed.restarted();
    queue.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS;
    tokio::time::advance(TIMEOUT * 2).await;
    let after = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    complete(
        &engine,
        &MemoryWorker::new(&recording, &cards, &after, true),
    )
    .await;

    after.assert_idle("decided");
    assert_eq!(recording.history.appends.offered().len(), 0);
    assert_eq!(
        queue.settled(),
        [ClaimSettlement::Complete(original.result_id)]
    );
    let inspected = recording.history.inspect(crashed.key, crashed.selected());
    let inspected = inspected
        .expect("the selected history reads")
        .state
        .terminal;
    let recovered = recording.results.accepted();
    let written =
        |decision: &TerminalSelection| serde_json::to_string(decision).expect("it encodes");
    for (reader, read) in [
        ("recovery", recovered),
        ("inspection", inspected.into_iter().collect()),
    ] {
        let [read] = read.as_slice() else {
            panic!("{reader}: one decision");
        };
        assert_eq!(read, original, "{reader}");
        assert_eq!(written(read), written(original), "{reader}");
    }
}

/// An execution that ended without an outcome ends the same way in the claim
/// after its worker died: the status, sanitized error and time the dead
/// worker held in memory, although its provider would now answer, and no
/// judgment.
///
/// # Panics
/// Panics when the failure changes, a result is recorded, or anything runs.
#[tokio::test(start_paused = true)]
async fn a_selected_failure_never_becomes_a_judgment() {
    let mut spec = dependent();
    spec["limits"]["timeout_seconds"] = json!(5);
    let (cards, began) = (registered(spec), chrono::Utc::now());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    queue.fail_next(usize::MAX);
    let agents = Arc::new(Agents {
        stall: true,
        ..Agents::default()
    });
    let crashed = Crashed::when(&cards, agents, true, recording, queue, |_, queue| {
        queue.offers() > 0
    })
    .await;
    // The value the dead worker held, which no decoder has seen.
    let live = crashed.live.as_ref().expect("live state");
    let original = live.failure.clone().expect("a failure");
    assert_eq!(original.status, VerificationExecutionStatus::TimedOut);
    let deadline = "the Verifier exceeded its execution deadline";
    assert_eq!(original.error.code, EXECUTION_TIMED_OUT);
    assert_eq!(original.error.message, deadline);
    assert!((began..=chrono::Utc::now()).contains(&original.ended_at));

    let (recording, queue) = crashed.restarted();
    let after = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let worker = MemoryWorker::new(&recording, &cards, &after, true);
    run_until(&engine, &worker, "the end", || !queue.settled().is_empty()).await;
    after.assert_idle("failed");
    let inspected = recording.history.inspect(crashed.key, crashed.selected());
    let inspected = inspected.expect("the selected history reads").state;
    assert_eq!(inspected.failure.as_ref(), Some(&original));
    assert_eq!(inspected.terminal, None);
    let ended = ClaimSettlement::Terminate(original.status, original.error);
    assert_eq!(queue.settled(), [ended]);
    assert_eq!(recording.results.offered().len(), 0);
    assert_eq!(queue.advances(), []);
}

/// While the batch holding its decision is slow, an execution uses no compute
/// and keeps its claim: the lease is renewed past its length and nothing is
/// delivered or settled. The decision counts only if the claim still holds
/// the execution once the batch is durable. After a cancellation, noticed or
/// not, or a takeover it is neither selected, delivered nor settled.
///
/// # Panics
/// Panics when compute outlives the graph, the claim is given up, or a
/// decision that lost its execution takes effect.
#[tokio::test(start_paused = true)]
async fn a_slow_decision_keeps_its_claim_without_compute() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    for ending in ["held", "cancelled", "seen cancelled", "taken over"] {
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let appends = &recording.history.appends;
        appends.release.forget_permits(Semaphore::MAX_PERMITS);
        appends.release.add_permits(whole.selections - 1);
        let agents = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let slow = async {
            until("the held decision", || {
                appends.offered().len() == whole.selections
            })
            .await;
            tokio::time::sleep(LEASE * 2).await;
            assert_eq!(agents.calls(), whole.agents.calls(), "{ending}");
            assert_eq!(worker.compute.available_permits(), 1, "{ending}: compute");
            let claims = || worker.held.lock().expect("held leases").len();
            assert_eq!(claims(), 1, "{ending}: the claim gave up its capacity");
            assert!(queue.try_claim().is_none(), "{ending}: the lease lapsed");
            assert_eq!(queue.offers(), 0, "{ending}: it settled too soon");
            assert_eq!(recording.results.offered().len(), 0, "{ending}");
            let _taken = match ending {
                "held" => None,
                "taken over" => {
                    queue.expire();
                    Some(queue.claim())
                }
                _ => {
                    queue.cancel(key);
                    None
                }
            };
            if ending == "seen cancelled" {
                until("the lost claim", || claims() == 0).await;
            }
            appends.release.add_permits(Semaphore::MAX_PERMITS);
            tokio::time::sleep(LEASE / 2).await;
            assert_eq!(claims(), 0, "{ending}: the claim never ended");
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), slow);

        let won = usize::from(ending == "held");
        assert_eq!(
            queue.advances().len(),
            whole.selections - 1 + won,
            "{ending}"
        );
        assert_eq!(recording.results.offered().len(), won, "{ending}");
        assert_eq!(queue.settled().len(), won, "{ending}");
        assert_eq!(
            agents.calls(),
            whole.agents.calls(),
            "{ending}: it ran again"
        );
    }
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
    let cards = registered(dependent());
    submit(&engine, &cards);
    let worker = MemoryWorker::new(&recording, &cards, &agents, false);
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
    agents.live.lock().expect("live state").take();
    assert_eq!(recording.history.ledger.used(), 0, "a drain keeps memory");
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
    let cards = registered(dependent());
    submit(&engine, &cards);
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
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
    let queue = MemoryQueue::holding(QUEUED);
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

/// A Verifier of two independent steps that each might record much, and one
/// that records little.
fn competing() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "wide", "action": agent(
                "Weigh {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "broad", "action": agent(
                "Weigh again {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "narrow", "action": agent(
                "Glance {{answer}}.", json!({ "answer": "inputs.answer" })) }
        ],
        "requirements": [
            equals("weighed", "steps.wide.output.outcome", json!("passed")),
            equals("again", "steps.broad.output.outcome", json!("passed"))
        ]
    })
}

/// While one step that might record much is open, another that fits alone but
/// not beside it, by bytes or by facts, reaches nothing, however long the
/// first takes; a small one goes on beside it. Once the first settled with
/// less than it might have, the other runs, and the execution completes
/// having asked every step once. Cancelled instead, it ends without the other
/// ever starting. Either way no memory is kept.
///
/// # Panics
/// Panics when the waiting step reaches a tool or the provider, small work
/// waits, unused room is lost, or memory is kept.
#[tokio::test(start_paused = true)]
async fn steps_that_do_not_fit_together_run_apart() {
    let bytes = EffectBound {
        result_bytes: Extent::LIMIT.bytes / 3,
        ..BOUND
    };
    let facts = EffectBound {
        tool_calls: 30_000,
        ..BOUND
    };
    for (bound, cancelled) in [(bytes, false), (facts, false), (bytes, true)] {
        let case = format!("{bound:?}, cancelled: {cancelled}");
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("wide", Some(bound)), ("broad", Some(bound))].into(),
            held: Some(("Weigh ", Semaphore::new(0))),
            ..Agents::default()
        });
        let cards = registered(competing());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let called = || {
            let mut calls = agents.calls();
            calls.retain(|(step, _)| step != "narrow");
            calls
        };
        let watched = async {
            until("the small step's end", || agents.reads() == 1).await;
            tokio::time::sleep(LEASE).await;
            assert_eq!(called().len(), 1, "{case}: both were started");
            assert_eq!(agents.calls().len(), 2, "{case}");
            assert_eq!(agents.requests().len(), 3, "{case}");
            if cancelled {
                queue.cancel(key);
                tokio::time::sleep(LEASE).await;
            } else {
                let (_, release) = agents.held.as_ref().expect("a hold");
                release.add_permits(Semaphore::MAX_PERMITS);
                until("the completion", || !queue.settled().is_empty()).await;
            }
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), watched);

        if cancelled {
            assert_eq!(called().len(), 1, "{case}: it started after all");
            assert_eq!(queue.settled(), [], "{case}");
        } else {
            let mut calls = called();
            calls.sort();
            let once = |step: &str| (step.to_owned(), 1);
            assert_eq!(calls, [once("broad"), once("wide")], "{case}");
            assert_eq!(agents.requests().len(), 6, "{case}: a step ran twice");
            assert_eq!(outcome(&recording)["verdict"], "passed", "{case}");
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}

/// Three steps that run at once each read a source within their own maximum,
/// and none is charged for what the others read. One admitted without any
/// evidence ends the execution when it reads the same source, though another
/// is still running with all of its own allowance unused.
///
/// # Panics
/// Panics when a step pays for another's source or reads on another's
/// allowance.
#[tokio::test(start_paused = true)]
async fn no_step_reads_on_the_allowance_of_another() {
    let none = EffectBound {
        evidence_bytes: 0,
        ..BOUND
    };
    for (case, bound, held) in [
        ("its own", BOUND, None),
        ("another's", none, Some("Weigh ")),
    ] {
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("narrow", Some(bound))].into(),
            source: Some(900),
            held: held.map(|prompt| (prompt, Semaphore::new(0))),
            ..Agents::default()
        });
        let cards = registered(competing());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        assert_eq!(agents.calls().len(), 3, "{case}: they run together");
        match (held, &queue.settled()[..]) {
            (None, [ClaimSettlement::Complete(_)]) => {
                let evidence = &recording.results.accepted()[0].outcome.evidence;
                assert_eq!(evidence.len(), 3, "{case}");
            }
            (Some(_), [ClaimSettlement::Terminate(_, error)]) => {
                assert_eq!(error.code, EXECUTION_EXHAUSTED, "{case}");
                assert_eq!(agents.reads(), 1, "{case}");
            }
            (_, settled) => panic!("{case}: {settled:?}"),
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}

/// An execution whose next step has no maximum, or whose history already
/// holds the most bytes or facts ordinary work may, reaches nothing and ends
/// with one stable failure, which fits what was kept for it. A worker that
/// died before delivering that failure is followed by one that reads the full
/// history and delivers the same.
///
/// # Panics
/// Panics when a step runs, the failure is lost or changes, or the execution
/// stays unfinished.
#[tokio::test(start_paused = true)]
async fn an_execution_that_cannot_go_on_ends_with_a_failure() {
    let ordinary = Extent::ORDINARY;
    for (case, bound, fills) in [
        ("no maximum", None, None),
        (
            "no bytes left",
            Some(BOUND),
            Some(Extent {
                facts: 0,
                ..ordinary
            }),
        ),
        (
            "no facts left",
            Some(BOUND),
            Some(Extent {
                bytes: 0,
                ..ordinary
            }),
        ),
    ] {
        let cards = registered(dependent());
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        queue.fail_next(usize::MAX);
        let agents = Arc::new(Agents {
            bounds: [("review", bound)].into(),
            ..Agents::default()
        });
        let filled = |queue: &MemoryQueue, key| {
            let history = &recording.history;
            let input = history.inspect(key, queue.selected(key)).expect("it reads");
            let full = fills.map(|fills| full(input.chain, fills));
            let Some((full, chain)) = full else {
                return;
            };
            history.frames.lock().expect("frames").extend(full);
            let end = chain.selected();
            queue.executions.lock().expect("queue").queued[0].selected = Some(end);
        };
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        filled(&queue, key);
        let start = queue.selected(key);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || queue.offers() > 0).await;
        agents.assert_idle(case);
        let end = advanced(&queue.advances(), start);
        let history = recording.history.inspect(key, end).expect("it reads");
        let used = history.chain.extent();
        assert!(used.fits(Extent::LIMIT), "{case}: {used:?}");
        assert_eq!(used.fits(ordinary), fills.is_none(), "{case}: {used:?}");
        let failure = history.state.failure.expect("a selected failure");
        assert_eq!(failure.error.code, EXECUTION_EXHAUSTED, "{case}");
        assert_eq!(history.state.invocations, [], "{case}");

        let fresh = MemoryQueue::default();
        let row = queue.executions.lock().expect("queue").queued[0].clone();
        fresh.executions.lock().expect("queue").queued = vec![row];
        let frames = recording.history.frames.lock().expect("frames").clone();
        let recording = answering(frames);
        let after = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), fresh.clone());
        let worker = MemoryWorker::new(&recording, &cards, &after, true);
        run_until(&engine, &worker, case, || !fresh.settled().is_empty()).await;
        after.assert_idle(case);
        let ended = ClaimSettlement::Terminate(failure.status, failure.error);
        assert_eq!(fresh.settled(), [ended], "{case}");
        assert_eq!(fresh.advances(), [], "{case}: it was decided twice");
    }
}

/// The frames of the revision after `chain` that takes its history to exactly
/// the bytes or the facts of `fills`, whichever is not zero, and their chain.
///
/// # Panics
/// Panics when no revision does.
fn full(chain: Chain, fills: Extent) -> (Vec<Frame<'static>>, Chain) {
    let ledger = ByteLedger::new(u64::MAX);
    let turn = |length: usize| Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(json!("x".repeat(length))),
    };
    let left = fills.less(chain.extent());
    let mut facts = Facts::new(&ledger);
    if left.facts == 0 {
        let empty = Extent::encoded(&turn(0)).expect("it encodes");
        let (prefix, frame) = (8, FRAME_BYTES as u64);
        let header = Extent::fact(0).bytes - prefix;
        let headers = left.bytes.div_ceil(frame + header) * header;
        let length = usize::try_from(left.bytes - headers - prefix - empty).expect("addressable");
        assert!(facts.capture_if(&turn(length), |added, _| added.bytes == left.bytes));
    }
    for _ in 0..left.facts {
        assert!(facts.capture_if(&turn(0), |_, _| true));
    }
    let next = chain.next(facts).expect("it fits the whole limit");
    (next.frames().map(Frame::into_owned).collect(), next.chain())
}

/// Without memory for what its next step may record, an execution defers: no
/// step starts, no attempt is spent and nothing is recorded. With memory
/// again it completes.
///
/// # Panics
/// Panics when pressure starts a step, spends an attempt, records progress or
/// ends the execution.
#[tokio::test(start_paused = true)]
async fn memory_pressure_only_defers() {
    let cards = registered(dependent());
    let restarted = (answering(Vec::new()), MemoryQueue::default());
    let (recording, queue) = &restarted;
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine, &cards);
    let ledger = &recording.history.ledger;
    let elsewhere = ledger.try_charge(ledger.available() - (1 << 16));
    let elsewhere = elsewhere.expect("free memory");
    deferred("no memory", RUNTIME_BUSY, &cards, &restarted).await;
    drop(elsewhere);
    queue.executions.lock().expect("queue").settled.clear();
    let agents = Arc::new(Agents::default());
    complete(
        &engine,
        &MemoryWorker::new(recording, &cards, &agents, true),
    )
    .await;
    assert_eq!(outcome(recording)["verdict"], "passed");
}

/// More unselected batches and repeated copies than a whole history may hold
/// change nothing about a restart: it takes the same next step once, with the
/// same requests, and needs no more memory than among a few of them but the
/// frame in hand.
///
/// # Panics
/// Panics when a loser is followed, a step differs or repeats, or memory
/// grows with what was not selected.
#[tokio::test(start_paused = true)]
async fn losers_change_neither_the_next_step_nor_its_memory() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    let crashed = Crashed::parking(&cards).await;
    let mut peaks = Vec::new();
    for (case, losers) in [("clean", 0), ("a few", 1), ("beyond the limit", 60)] {
        let restarted = crashed.restarted();
        let history = &restarted.0.history;
        let elsewhere = ByteLedger::new(u64::MAX);
        let mut noise = Vec::new();
        for revision in crashed.advances.iter().map(Selection::previous) {
            let chain = history.inspect(crashed.key, revision).expect("it reads");
            for loser in 0..losers {
                let mut facts = Facts::new(&elsewhere);
                let turn = Fact::Turn {
                    session: Cow::Borrowed("lost"),
                    turn: Cow::Owned(json!([loser, "x".repeat(300_000)])),
                };
                assert!(facts.capture_if(&turn, |_, _| true));
                let loser = chain.chain.next(facts).expect("it fits");
                noise.extend(loser.frames().map(Frame::into_owned));
            }
        }
        for _ in 0..losers {
            noise.extend(crashed.frames.iter().cloned());
        }
        let bytes = noise.iter().map(|frame| frame.bytes.len()).sum::<usize>();
        if losers == 60 {
            assert!(bytes as u64 > Extent::LIMIT.bytes, "{bytes}");
        }
        history.frames.lock().expect("frames").extend(noise);
        resumed(case, &cards, &whole, &crashed, &restarted).await;
        peaks.push(history.ledger.peak());
    }
    assert_eq!(peaks[1], peaks[2], "losers accumulate");
    assert!(peaks[2] <= peaks[0] + FRAME_BYTES as u64, "{peaks:?}");
}

/// An input that is small as stored and large as decoded is admitted by its
/// decoded size. With memory for several of its stored copies an execution
/// only defers, starting nothing; so it does with memory to decode it and not
/// for the copies its run makes, which gets it as far as dispatch. With
/// memory for all of them it completes, and its delivery keeps none.
///
/// # Panics
/// Panics when it is decoded into memory nobody has, a refused run copied it,
/// the second refusal comes before it was decoded, or memory is kept.
#[tokio::test(start_paused = true)]
async fn a_compact_input_waits_for_the_memory_it_decodes_into() {
    let cards = registered(dependent());
    let restarted = (answering(Vec::new()), MemoryQueue::default());
    let (recording, queue) = &restarted;
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let items = 100_000;
    let answer = json!({ "items": vec![0; items] });
    let decoded = Footprint::of(&answer).expect("it encodes").decoded;
    submit_over(&engine, &cards, answer);
    let ledger = &recording.history.ledger;
    // It is decoded through buffers as large, and its run then copies it
    // twice beside it.
    for (case, free, dispatched) in [
        ("not decoded", 8 * items as u64, false),
        ("not copied", decoded * 5 / 2, true),
    ] {
        let elsewhere = ledger.try_charge(ledger.available() - free);
        let elsewhere = elsewhere.expect("free memory");
        let agents = deferred(case, RUNTIME_BUSY, &cards, &restarted).await;
        assert_eq!(agents.copies.load(Ordering::SeqCst), 0, "{case}: copied");
        let reached = agents.live.lock().expect("live state").take();
        assert_eq!(reached.is_some(), dispatched, "{case}");
        drop(reached);
        assert_eq!(ledger.available(), free, "{case}: memory is kept");
        drop(elsewhere);
    }
    queue.executions.lock().expect("queue").settled.clear();
    let agents = Arc::new(Agents::default());
    let worker = MemoryWorker::new(recording, &cards, &agents, true);
    complete(&engine, &worker).await;
    assert_eq!(agents.copies.load(Ordering::SeqCst), 1);
    agents.live.lock().expect("live state").take();
    assert_eq!(ledger.used(), 0, "a delivery keeps memory");
}

/// A Verifier whose step `first` is asked to `prompt` over `answer`, and is
/// followed by `after`.
fn followed(prompt: &str) -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "first", "action": agent(
                &format!("{prompt} {{{{answer}}}}."), json!({ "answer": "inputs.answer" })) },
            { "id": "after", "action": agent(
                "Finish {{first}}.", json!({ "first": "steps.first.output" })) }
        ],
        "requirements": [equals("ended", "steps.after.output.outcome", json!("passed"))]
    })
}

/// An attempt that tries to go past the maximum it was admitted with, though
/// its history has nearly everything left, is stopped before the effect: the
/// provider gets no call whose turn has no room, the tool no run past its
/// count, and nothing after a result or a source it had no room for starts.
/// One that stays within reaches the end, its sources in the outcome.
///
/// # Panics
/// Panics when an excess reaches the provider or the tool, later work starts,
/// or the execution ends otherwise.
#[tokio::test(start_paused = true)]
async fn an_attempt_past_its_maximum_reaches_nothing_more() {
    let turns = |records| EffectBound { records, ..BOUND };
    let short = |record_bytes| EffectBound {
        record_bytes,
        ..BOUND
    };
    let returns = |result_bytes| EffectBound {
        result_bytes,
        ..BOUND
    };
    let calls = |tool_calls| EffectBound {
        tool_calls,
        ..BOUND
    };
    let ends = Some(EXECUTION_EXHAUSTED);
    // The prompt, bound, source read, provider calls with tool runs, and
    // failure.
    for (case, prompt, bound, source, (requests, reads), failure) in [
        ("within", "Review", BOUND, Some(900), (4, 2), None),
        ("a first turn", "Probe", turns(0), None, (0, 0), ends),
        ("a second turn", "Probe", turns(1), None, (1, 1), ends),
        ("a third turn", "Probe", turns(2), None, (2, 2), ends),
        ("a long turn", "Probe", short(10), None, (1, 1), ends),
        ("a second read", "Probe", calls(1), None, (2, 1), None),
        ("a long result", "Review", returns(10), None, (2, 1), ends),
        ("a long source", "Review", BOUND, Some(1100), (2, 1), ends),
    ] {
        let cards = registered(followed(prompt));
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("first", Some(bound))].into(),
            source,
            ..Agents::default()
        });
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        assert_eq!(agents.requests().len(), requests, "{case}");
        assert_eq!(agents.reads(), reads, "{case}");
        let settled = queue.settled();
        let [ended] = &settled[..] else {
            panic!("{case}: {settled:?}");
        };
        match (failure, ended) {
            (Some(code), ClaimSettlement::Terminate(_, error)) => {
                assert_eq!(error.code, code, "{case}");
                assert_eq!(agents.calls().len(), 1, "{case}: later work started");
            }
            (None, ClaimSettlement::Complete(_)) => {
                let evidence = &recording.results.accepted()[0].outcome.evidence;
                let read = if source.is_some() { reads } else { 0 };
                assert_eq!(evidence.len(), read, "{case}");
            }
            _ => panic!("{case}: {ended:?}"),
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}
