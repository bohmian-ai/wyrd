//! The engine's worker over the in-memory queue: real submissions, claims,
//! renewals and graph runs, restarted from stored values alone.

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

use vala_verify_history::Facts;

use super::*;
use crate::claim::{RUNTIME_BUSY, STATE_UNAVAILABLE};
use crate::dispatch::tests::{Consumed, MemoryScope, sessions};
use crate::state::tests::{report, row};
use crate::{
    Claim, ClaimFacts, ClaimHost, ClaimTarget, Dispatcher, EngineOutcome, PublicationAcceptance,
    PublicationBudget, PublicationCall, ReadFailure, RunState, SelectedProgress, StateError,
    StateRow, approval_id,
};

mod limits;
mod recovery;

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
    /// The [`label`] and attempt of every tool session opened, in order.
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
    /// The bytes of one further source all those tool runs read, and whether
    /// each is charged for it as if it were its own.
    shared: Option<(usize, bool)>,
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
    /// The attempt it reads and publishes as.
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
                let mut sources = self.agents.sources.lock().expect("sources");
                let mut reads = |slot: String, length| {
                    let slot = SlotName::new(slot).expect("slot");
                    let value = json!("x".repeat(length));
                    let source = InputDeclaration::Json { value };
                    let first = || (self.producer.clone(), source);
                    sources.entry(slot).or_insert_with(first);
                };
                reads(format!("read_{read}"), length);
                match self.agents.shared {
                    Some((length, true)) => reads(format!("shared_{read}"), length),
                    Some((length, false)) => reads("shared".to_owned(), length),
                    None => {}
                }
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
            key: HistoryKey {
                tenant: queued.tenant,
                execution: queued.execution_id,
                admission_at: DateTime::UNIX_EPOCH,
            },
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
    key: HistoryKey,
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
            approval_id: approval_id(self.key.execution, &occurrence),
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
        SelectedProgress::new(recording, (), self.lease.clone(), self.key, self.selected)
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
            Err(error) => return EngineOutcome::classify(self.key.execution, error),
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
            Err(error) => EngineOutcome::classify(self.key.execution, error),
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

    /// Complete by the selection's result identity, noting the selection the
    /// claim settles with. Nothing else records it.
    fn result(
        &self,
        selected: &TerminalSelection,
        _attribution: Attribution,
    ) -> Option<(VerificationResultId, ())> {
        self.worker.recording.results.note(selected.clone());
        Some((selected.result_id, ()))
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
    let release = &recording.history.appends.release;
    release.add_permits(Semaphore::MAX_PERMITS);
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
        admission_at: DateTime::UNIX_EPOCH,
    };
    let input = Admission {
        identity: cards.row.identity.clone(),
        inputs: serde_json::from_value(json!({
            "answer": { "kind": "json", "value": answer }
        }))
        .expect("the input decodes"),
        routes: BTreeMap::new(),
        source: None,
    };
    let reservation = engine.reserve_submission().expect("capacity");
    engine
        .submit_history(reservation, key, &(), &cards.spec, &input, QUEUED)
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
