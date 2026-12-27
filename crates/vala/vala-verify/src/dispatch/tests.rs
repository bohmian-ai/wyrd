//! Dispatch over an in-memory scope that counts every operation it runs.

pub(crate) mod sessions;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vala_verify_agent::{
    AgentCardResolver, AgentResources, AgentToolset, EvidenceMedia, Journal, JournalError,
    JournalEvent, PreparedSchemas, Prompt, PromptCardResolver, ProviderError, ProviderResponse,
    ToolLimits, ToolRegistry, ToolSession, WyrdGatewayCall, WyrdGatewayCaller,
};
use vala_verify_eval::{
    ActionExecutor, ActionOutput, BlockCall, BlockClock, BlockError, CallInput, CallValue,
    DriftChecks, EffectBound, EvidenceReader, Position, ToolCallsOwner, TraceSource,
    TraceUnavailable,
};
use wyrd_runtime::resources::{ProcessResources, Workload};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::{AgentSpec, BuiltinTool, McpSelection};
use wyrd_spec::card::verifier::{Action, Check, CodeCall, CodeSource, VerifierSpec};
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::ids::TraceId;
use wyrd_spec::vala::trace::SpanRecord;
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, ExecutedOutcome, InputDeclaration, Producer, Publication,
    PublicationContent, PublicationKind, RequirementOutcome,
};
use wyrd_spec::verification::{PublicationName, TaskId};

use super::{
    Dispatcher, ExecutionScope, PublicationHost, PublicationSource, PublishCall, Publisher,
};
use crate::engine::tests::MemoryRecording;
use crate::state::tests::{fresh, writer};
use crate::state::{PublicationAcceptance, PublicationBudget, PublicationCall, RunState};

/// What one scope was asked to do.
#[derive(Default)]
struct Asked {
    /// Agent resources built.
    agents: AtomicUsize,
    /// Model calls the gateway received.
    models: AtomicUsize,
    /// Code runs started.
    code: AtomicUsize,
    /// Pinned evidence extractions.
    extracts: AtomicUsize,
    /// Pull request acquisitions.
    acquisitions: AtomicUsize,
}

/// The operation counts `(agents, models, code, extracts, acquisitions)`.
type Counts = (usize, usize, usize, usize, usize);

impl Asked {
    /// Every count.
    fn counts(&self) -> Counts {
        let read = |count: &AtomicUsize| count.load(Ordering::SeqCst);
        (
            read(&self.agents),
            read(&self.models),
            read(&self.code),
            read(&self.extracts),
            read(&self.acquisitions),
        )
    }
}

/// Replaces the Agent resources a scope would supply.
type Supply = Box<dyn Fn(AgentResources) -> AgentResources + Send + Sync>;

/// One execution's in-memory operations.
#[derive(Default)]
pub(crate) struct MemoryScope {
    /// What was asked of this scope.
    asked: Arc<Asked>,
    /// What every code run and model call answers.
    answer: Value,
    /// The accepted pull request source.
    pull_request: Option<&'static str>,
    /// Schemas Agent and code checks share.
    schemas: Arc<PreparedSchemas>,
    /// Holds each code run until released, once it announced its start.
    hold: Option<Arc<Notify>>,
    /// Set for a scope whose code runs write a file and publish it.
    execution: Option<MemoryExecution>,
    /// Set for a claim of a queued execution, whose Agents keep sessions.
    claim: Option<Arc<sessions::Claim>>,
    /// Set for a scope another module's host supplies the Agents of.
    supply: Option<Supply>,
    /// The most that scope's blocks record, by id.
    bound: Option<Bound>,
    /// What that scope's tools read beyond the supplied evidence.
    consumed: Consumed,
}

/// Sources tools read and the step attempt that read each, shared with the
/// host whose tools read them.
pub(crate) type Consumed = Arc<Mutex<BTreeMap<SlotName, (Option<Producer>, InputDeclaration)>>>;

/// The most the block of an id records, when it has a maximum.
type Bound = Box<dyn Fn(&TaskId) -> Option<EffectBound> + Send + Sync>;

impl MemoryScope {
    /// A scope whose Agents reach what `supply` makes of its own resources,
    /// each block recording at most its `bound`, and whose tools add what
    /// they read to `consumed`.
    pub(crate) fn supplied(
        consumed: Consumed,
        bound: impl Fn(&TaskId) -> Option<EffectBound> + Send + Sync + 'static,
        supply: impl Fn(AgentResources) -> AgentResources + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            supply: Some(Box::new(supply)),
            bound: Some(Box::new(bound)),
            consumed,
            ..Self::default()
        })
    }
}

/// The retained side of one scope's execution.
struct MemoryExecution {
    /// The execution's live state, holding its receipts.
    run: Arc<RunState<MemoryRecording>>,
    /// The execution's workspace files.
    workspace: Mutex<Vec<Value>>,
    /// Holds each code run between writing and publishing until every
    /// concurrent scope has written.
    written: Arc<Barrier>,
}

#[async_trait]
impl TraceSource for MemoryScope {
    /// Holds no trace.
    ///
    /// # Errors
    /// Never fails.
    async fn fetch(
        &self,
        _trace_id: TraceId,
        _deadline: Duration,
    ) -> Result<Arc<Vec<SpanRecord>>, TraceUnavailable> {
        Ok(Arc::default())
    }
}

/// Evidence holding nothing citable or renderable but what tools read.
#[derive(Default)]
struct NoEvidence(Consumed);

impl NoEvidence {
    /// The sources whose reader is `by`.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn read(&self, by: impl Fn(Option<&Producer>) -> bool) -> BTreeMap<SlotName, InputDeclaration> {
        let sources = self.0.lock().expect("sources");
        let read = sources.iter().filter(|(_, (at, _))| by(at.as_ref()));
        read.map(|(slot, (_, source))| (slot.clone(), source.clone()))
            .collect()
    }
}

#[async_trait]
impl EvidenceReader for NoEvidence {
    /// Accepts every citation.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(vec![None; citations.len()])
    }

    /// What tools read.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn consumed(&self) -> BTreeMap<SlotName, InputDeclaration> {
        self.read(|_| true)
    }

    /// What tools read for `producer`, or for a check, which is not named.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn consumed_by(&self, producer: &Producer) -> BTreeMap<SlotName, InputDeclaration> {
        self.read(|at| at.is_none_or(|at| at == producer))
    }
}

/// Media evidence, spelled from the refusal's own type.
type Media = (
    vala_verify_agent::MediaRef,
    Box<dyn std::any::Any + Send + Sync>,
);

#[async_trait]
impl EvidenceMedia for NoEvidence {
    /// Holds no media.
    ///
    /// # Errors
    /// Always refuses.
    async fn media(&self, _evidence: &InputDeclaration) -> Result<Media, BlockError> {
        Err(super::terminal("no media"))
    }
}

/// Card lookups, a tool-less toolset, a journal and a counted gateway.
struct MemoryAgent {
    /// Where the gateway counts its calls.
    asked: Arc<Asked>,
    /// What every model call answers.
    answer: Value,
}

#[async_trait]
impl AgentCardResolver for MemoryAgent {
    /// Holds no Agent Card.
    ///
    /// # Errors
    /// Always refuses.
    async fn resolve(&self, _agent: &CardRef) -> Result<AgentSpec, BlockError> {
        Err(super::terminal("no registry"))
    }
}

#[async_trait]
impl PromptCardResolver for MemoryAgent {
    /// Holds no Prompt Card.
    ///
    /// # Errors
    /// Always refuses.
    async fn resolve(&self, _prompt: &CardRef) -> Result<Prompt, BlockError> {
        Err(super::terminal("no registry"))
    }
}

#[async_trait]
impl AgentToolset for MemoryAgent {
    /// Open a session holding no tool.
    ///
    /// # Errors
    /// Never fails.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let limits = ToolLimits {
            max_result_bytes: 1024,
            max_argument_bytes: 1024,
            max_calls: 4,
        };
        Ok(ToolSession::new(
            ToolRegistry::default(),
            limits,
            Box::new(()),
        ))
    }
}

#[async_trait]
impl Journal for MemoryAgent {
    /// Drops the event.
    ///
    /// # Errors
    /// Never fails.
    async fn append(&self, _event: JournalEvent) -> Result<(), JournalError> {
        Ok(())
    }
}

#[async_trait]
impl WyrdGatewayCaller for MemoryAgent {
    /// Count the call and answer it with the scope's answer.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the static answer is not a provider response.
    async fn call(
        &self,
        _call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<ProviderResponse, ProviderError> {
        self.asked.models.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::from_value(json!({
            "id": "answer", "object": "chat.completion", "created": 0, "model": "gpt-4o",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {
                "role": "assistant", "content": self.answer.to_string()}}]
        }))
        .expect("a chat completion"))
    }
}

impl ExecutionScope for MemoryScope {
    type PullRequest = &'static str;

    /// What the scope was given for the block.
    fn action_bound(&self, call: &BlockCall<'_, Action>) -> Option<EffectBound> {
        self.bound.as_ref()?(call.id)
    }

    /// As [`Self::action_bound`].
    fn check_bound(&self, call: &BlockCall<'_, Check>) -> Option<EffectBound> {
        self.bound.as_ref()?(call.id)
    }

    /// [`NoEvidence`].
    fn evidence(&self) -> Arc<dyn EvidenceReader> {
        Arc::new(NoEvidence(Arc::clone(&self.consumed)))
    }

    /// The scope's schemas.
    fn schemas(&self) -> &Arc<PreparedSchemas> {
        &self.schemas
    }

    /// Count the request and answer with [`MemoryAgent`], or with what the
    /// scope's claim supplies instead.
    fn agent(self: &Arc<Self>) -> AgentResources {
        self.asked.agents.fetch_add(1, Ordering::SeqCst);
        let agent = Arc::new(MemoryAgent {
            asked: Arc::clone(&self.asked),
            answer: self.answer.clone(),
        });
        let resources = AgentResources {
            agents: Arc::clone(&agent) as Arc<dyn AgentCardResolver>,
            prompts: Arc::clone(&agent) as Arc<dyn PromptCardResolver>,
            evidence: Arc::new(NoEvidence::default()),
            toolset: Arc::clone(&agent) as Arc<dyn AgentToolset>,
            gateway: Arc::clone(&agent) as Arc<dyn WyrdGatewayCaller>,
            routes: BTreeMap::new(),
            journal: agent,
            session: None,
        };
        match (&self.claim, &self.supply) {
            (Some(claim), _) => claim.supply(resources),
            (None, Some(supply)) => supply(resources),
            (None, None) => resources,
        }
    }

    /// The scope's source.
    fn pull_request(&self) -> Option<&&'static str> {
        self.pull_request.as_ref()
    }

    /// Count the acquisition and name the source.
    ///
    /// # Errors
    /// Never fails.
    fn extract_pull_request(
        &self,
        source: &&'static str,
    ) -> impl Future<Output = Result<ActionOutput, BlockError>> {
        self.asked.acquisitions.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(output(json!({ "pull_request": source }))))
    }

    /// Count the extraction and return the evidence itself.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the evidence does not serialize.
    fn extract(
        &self,
        evidence: &InputDeclaration,
    ) -> impl Future<Output = Result<ActionOutput, BlockError>> {
        self.asked.extracts.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(output(json!({ "evidence": evidence }))))
    }

    /// Count the run, wait while held, and give the scope's answer; in an
    /// execution, instead write the bound inputs to its workspace, publish
    /// that under one fixed call and name, and give the workspace.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when the publication is refused.
    ///
    /// # Panics
    /// Panics when the workspace is poisoned or the static name is invalid.
    async fn run_code(
        &self,
        call: &CodeCall,
        inputs: &BTreeMap<String, CallInput>,
        _deadline: Instant,
    ) -> Result<(Value, CallProvenance), BlockError> {
        self.asked.code.fetch_add(1, Ordering::SeqCst);
        if let Some(hold) = &self.hold {
            hold.notified().await;
        }
        let mut answer = self.answer.clone();
        if let Some(execution) = &self.execution {
            let written = {
                let mut files = execution.workspace.lock().expect("workspace");
                files.extend(inputs.values().filter_map(|input| match &input.value {
                    CallValue::Json(value) => Some(Value::clone(value)),
                    _ => None,
                }));
                Value::Array(files.clone())
            };
            execution.written.wait().await;
            Publisher::bind(Some(&execution.run), Some(&producer()))?
                .publish(
                    self,
                    "call-1",
                    PublicationName::new("report").expect("name"),
                    PublicationSource::Json(written.clone()),
                )
                .await
                .map_err(|held| super::terminal(&format!("{held:?}")))?;
            answer = written;
        }
        let CodeSource::Inline(source) = &call.source else {
            return Err(super::terminal("only inline code runs here"));
        };
        let provenance = CallProvenance::Code {
            sha256: Sha256Hex::digest(source.as_bytes()),
            runtime: call.runtime,
        };
        Ok((answer, provenance))
    }
}

impl PublicationHost<RunState<MemoryRecording>> for MemoryScope {
    type Error = PublicationAcceptance;

    /// Accept the path itself, as a value naming it.
    ///
    /// # Errors
    /// Returns every acceptance but [`PublicationAcceptance::Accepted`].
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn publish_path(
        &self,
        run: &RunState<MemoryRecording>,
        call: &PublishCall,
        path: &str,
    ) -> impl Future<Output = Result<PublicationKind, PublicationAcceptance>> {
        std::future::ready(self.publish_json(run, call, json!({ "path": path })))
    }

    /// Accept `value` into `run`.
    ///
    /// # Errors
    /// Returns every acceptance but [`PublicationAcceptance::Accepted`].
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn publish_json(
        &self,
        run: &RunState<MemoryRecording>,
        call: &PublishCall,
        value: Value,
    ) -> Result<PublicationKind, PublicationAcceptance> {
        let arguments = Sha256Hex::digest(value.to_string().as_bytes());
        let publication = Publication {
            name: call.name.clone(),
            producer: call.producer.clone(),
            content: PublicationContent::Json { value },
        };
        match run.accept_publication(
            PublicationCall {
                publication: &publication,
                call_id: &call.id,
                arguments: &arguments,
                objects: &[],
                retained_bytes: 1,
            },
            PublicationBudget {
                max_count: 4,
                max_bytes: 4,
            },
        ) {
            PublicationAcceptance::Accepted => Ok(publication.content.kind()),
            refused => Err(refused),
        }
    }
}

/// An action output of `value` without provenance.
fn output(value: Value) -> ActionOutput {
    ActionOutput {
        output: value.into(),
        provenance: None,
    }
}

/// A passing Verdict as an Agent or code spells it.
fn verdict() -> Value {
    json!({"outcome": "passed", "reason": "judged", "citations": []})
}

/// The step attempt test code publishes as.
///
/// # Panics
/// Panics when the static task ID is invalid.
fn producer() -> Producer {
    Producer {
        step_id: TaskId::new("write").expect("task id"),
        item_index: None,
        iteration_index: None,
        attempt: 1,
    }
}

/// An Agent block body with `tools`, routed through the gateway.
fn agent(tools: &[&str]) -> Value {
    json!({
        "kind": "agent",
        "agent": {
            "execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
            "tool_names": tools,
            "prompt": {"provider": "openai", "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Judge {{claim}}."}],
                "response_format": "verdict"}
        },
        "inputs": {"claim": "inputs.claim"}
    })
}

/// A code block body taking the claim.
fn code() -> Value {
    json!({"kind": "code", "entrypoint": "f", "source": {"inline": "def f(claim): ..."},
        "inputs": {"claim": "inputs.claim"}})
}

/// A Verifier over one JSON `claim` with `steps` and one requirement per
/// `check`.
///
/// # Panics
/// Panics when the result is not a valid Verifier.
fn verifier(steps: &Value, checks: &[Value]) -> Arc<VerifierSpec> {
    let requirements: Vec<Value> = checks
        .iter()
        .enumerate()
        .map(
            |(at, check)| json!({"id": format!("r{at}"), "statement": "It holds.", "check": check}),
        )
        .collect();
    let spec: VerifierSpec = serde_json::from_value(json!({
        "inputs": {"claim": {"type": "json"}}, "steps": steps, "requirements": requirements,
    }))
    .expect("Verifier spec");
    spec.validate().expect("valid Verifier");
    Arc::new(spec)
}

/// Run `spec` over `claim` through the real graph of `scope`, restored from
/// its queued claim when it has one.
///
/// # Panics
/// Panics when the graph fails.
async fn run(scope: &Arc<MemoryScope>, spec: Arc<VerifierSpec>, claim: &str) -> ExecutedOutcome {
    let evidence = BTreeMap::from([(
        "claim".parse().expect("slot"),
        InputDeclaration::Json {
            value: json!(claim),
        },
    )]);
    let graph = Dispatcher::graph(
        Arc::clone(scope),
        DriftChecks::default(),
        BlockClock::default(),
        false,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let judged = match &scope.claim {
        Some(claim) => claim.restore(graph).run(spec, evidence, deadline).await,
        None => graph.run(spec, evidence, deadline).await,
    };
    judged.expect("the graph judges").value
}

/// Run the action `block` over `from` directly on `scope`'s dispatcher.
///
/// # Errors
/// Returns the dispatcher's refusal.
///
/// # Panics
/// Panics when `block` is not an action.
async fn act(
    scope: &Arc<MemoryScope>,
    block: Value,
    from: Option<CallValue>,
) -> Result<Value, BlockError> {
    let block: Action = serde_json::from_value(block).expect("action");
    let id = producer().step_id;
    let dispatcher = Dispatcher {
        scope: Arc::clone(scope),
        agent: OnceLock::new(),
    };
    let input = |value| CallInput {
        value,
        sources: BTreeSet::new(),
    };
    ActionExecutor::execute(
        &dispatcher,
        BlockCall {
            id: &id,
            position: Position::Step,
            block: &block,
            inputs: from
                .map(|value| ("from".to_owned(), input(value)))
                .into_iter()
                .collect(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            attempt: 1,
            item_index: None,
            iteration_index: None,
            tool_calls: ToolCallsOwner::default().handle(),
        },
    )
    .await
    .map(|ran| ran.output.value)
}

/// Each block costs only its own operation: a native check asks for
/// nothing, two Agent checks build one Agent and no Python, and an Agent
/// whose declared tool the host does not bind is refused before any model
/// call.
///
/// # Panics
/// Panics when a verdict or an operation count differs.
#[tokio::test]
async fn blocks_acquire_only_the_operation_they_need() {
    let native = json!({"kind": "assert", "path": "inputs.claim", "operator": "is_not_null"});
    let missing = agent(&["cards.list"]);
    let (passed, inconclusive) = (RequirementOutcome::Passed, RequirementOutcome::Inconclusive);
    for (case, checks, outcome, counts) in [
        ("native", vec![native], passed, (0, 0, 0, 0, 0)),
        (
            "model",
            vec![agent(&[]), agent(&[])],
            passed,
            (1, 2, 0, 0, 0),
        ),
        ("missing tool", vec![missing], inconclusive, (1, 0, 0, 0, 0)),
    ] {
        let scope = Arc::new(MemoryScope {
            answer: verdict(),
            ..MemoryScope::default()
        });
        let judged = run(&scope, verifier(&json!([]), &checks), "x").await;
        for requirement in &judged.requirements {
            assert_eq!(requirement.result.outcome, outcome, "{case}: {judged:?}");
        }
        assert_eq!(scope.asked.counts(), counts, "{case}");
    }
}

/// One code operation serves both block kinds: an action keeps the raw
/// answer as its output while a check decodes it as its Verdict. An Agent
/// check given the same answer decides alike: both keep a valid Verdict and
/// leave an answer that is none inconclusive.
///
/// # Panics
/// Panics when an output, outcome or run count differs, or the Agent and
/// code checks disagree.
#[tokio::test]
async fn a_code_answer_is_an_output_or_a_verdict_by_its_block() {
    for (answer, outcome) in [
        (verdict(), RequirementOutcome::Passed),
        (json!({"score": 1}), RequirementOutcome::Inconclusive),
    ] {
        let scope = Arc::new(MemoryScope {
            answer: answer.clone(),
            ..MemoryScope::default()
        });
        let steps = json!([{"id": "work", "action": code()}]);
        let judged = run(&scope, verifier(&steps, &[code(), agent(&[])]), "x").await;
        assert_eq!(judged.steps[0].output.as_ref(), Some(&answer));
        for requirement in &judged.requirements {
            assert_eq!(requirement.result.outcome, outcome, "{answer}: {judged:?}");
        }
        assert_eq!(scope.asked.code.load(Ordering::SeqCst), 2);
        assert_eq!(scope.asked.agents.load(Ordering::SeqCst), 1);
    }
}

/// `extract` reads the pinned evidence it is bound to, the `pull_request`
/// extractor the accepted source, and each refuses before any acquisition
/// without one.
///
/// # Panics
/// Panics when an extraction reads the other source or a refusal acquires.
#[tokio::test]
async fn extraction_reads_only_its_own_source() {
    let pinned = json!({"kind": "extract", "from": "inputs.sheet"});
    let accepted = json!({"kind": "extract", "from": "inputs.pull_request",
        "extractor": "pull_request"});
    let file = InputDeclaration::File {
        sha256: Sha256Hex::digest(b"a,b"),
        size_bytes: 3,
        format: "csv".parse().expect("format"),
        filename: None,
    };
    let evidence = || Some(CallValue::Evidence(file.clone()));
    let scope = Arc::new(MemoryScope {
        pull_request: Some("octo/repo#7"),
        ..MemoryScope::default()
    });
    let read = act(&scope, pinned.clone(), evidence()).await;
    assert_eq!(read, Ok(json!({ "evidence": file })));
    assert_eq!(scope.asked.counts(), (0, 0, 0, 1, 0));
    let read = act(&scope, accepted.clone(), None).await;
    assert_eq!(read, Ok(json!({"pull_request": "octo/repo#7"})));
    assert_eq!(scope.asked.counts(), (0, 0, 0, 1, 1));

    let absent = Arc::new(MemoryScope::default());
    let json = Some(CallValue::Json(json!(1).into()));
    for (block, from, reason) in [
        (accepted, evidence(), "accepted source"),
        (pinned, json, "only media evidence"),
    ] {
        match act(&absent, block, from).await {
            Err(BlockError::Terminal { reason: refused }) => {
                assert!(refused.contains(reason), "{refused}");
            }
            other => panic!("expected a terminal refusal, got {other:?}"),
        }
    }
    assert_eq!(absent.asked.counts(), (0, 0, 0, 0, 0));
}

/// A person decides an approval: dispatching one runs nothing.
///
/// # Panics
/// Panics when the approval is not refused or any operation ran.
#[tokio::test]
async fn an_approval_runs_no_operation() {
    let scope = Arc::new(MemoryScope::default());
    let approval = json!({"kind": "approval", "message": "Ship it?"});
    let refused = act(&scope, approval, None).await;
    assert!(
        matches!(&refused, Err(BlockError::Terminal { reason }) if reason.contains("a person")),
        "{refused:?}"
    );
    assert_eq!(scope.asked.counts(), (0, 0, 0, 0, 0));
}

/// Cancelling the execution's operation refuses the running call as busy
/// and every later one before it reaches the host.
///
/// # Panics
/// Panics when a call outlives the cancellation or a later one starts.
#[tokio::test(start_paused = true)]
async fn cancellation_refuses_the_running_and_every_later_call() {
    let scope = Arc::new(MemoryScope {
        hold: Some(Arc::default()),
        ..MemoryScope::default()
    });
    let victim = CancellationToken::new();
    let resources = ProcessResources::new(NonZeroUsize::MIN, 1 << 30, 1 << 30);
    let operation = resources.workloads().begin(
        Workload::Verification,
        Some(DataTenantId::new_v7()),
        Some(victim.clone()),
    );
    let busy = |ran: &Result<Value, BlockError>| matches!(ran, Err(BlockError::Busy { .. }));
    operation
        .scope(async {
            let mut running = std::pin::pin!(act(&scope, code(), None));
            tokio::time::timeout(Duration::from_secs(1), &mut running)
                .await
                .expect_err("the host holds the run");
            assert_eq!(scope.asked.counts(), (0, 0, 1, 0, 0));
            victim.cancel();
            let ran = running.await;
            assert!(busy(&ran), "{ran:?}");
            for block in [code(), agent(&[])] {
                let ran = act(&scope, block, None).await;
                assert!(busy(&ran), "{ran:?}");
            }
        })
        .await;
    assert_eq!(scope.asked.counts(), (0, 0, 1, 0, 0), "nothing new began");
}

/// Two interleaved executions using one call ID, name and step keep their
/// own workspace files and receipts.
///
/// # Panics
/// Panics when either execution sees or keeps the other's content.
#[tokio::test]
async fn concurrent_scopes_keep_their_own_workspace_and_receipts() {
    let written = Arc::new(Barrier::new(2));
    let scope = || {
        let (run, _storage) = writer(fresh(), CancellationToken::new());
        Arc::new(MemoryScope {
            execution: Some(MemoryExecution {
                run: Arc::new(run),
                workspace: Mutex::default(),
                written: Arc::clone(&written),
            }),
            ..MemoryScope::default()
        })
    };
    let (left, right) = (scope(), scope());
    let steps = json!([{"id": "write", "action": code()}]);
    let present =
        json!({"kind": "assert", "path": "steps.write.output", "operator": "is_not_null"});
    let spec = verifier(&steps, &[present]);
    let (first, second) = tokio::join!(
        run(&left, Arc::clone(&spec), "left"),
        run(&right, spec, "right")
    );
    for (scope, judged, own) in [(left, first, "left"), (right, second, "right")] {
        assert_eq!(judged.steps[0].output, Some(json!([own])));
        let run = &scope.execution.as_ref().expect("an execution").run;
        let kept: Vec<_> = run
            .publications(&producer().step_id)
            .into_iter()
            .map(|kept| kept.publication.content)
            .collect();
        assert_eq!(
            kept,
            [PublicationContent::Json {
                value: json!([own])
            }]
        );
    }
}

/// A publication needs exactly one source, and only a step of a recorded
/// execution may publish; the chosen source decides the host operation.
///
/// # Panics
/// Panics when a source is misread or an unscoped caller may publish.
#[tokio::test]
async fn publications_need_one_source_and_a_recorded_step() {
    let path = || Some("/work/out".to_owned());
    for (path, value) in [(None, None), (path(), Some(json!(1)))] {
        let refused = PublicationSource::select(path, value).expect_err("not one source");
        assert_eq!(refused.problem().details["rule"], "publication_source");
    }
    let (run, _storage) = writer(fresh(), CancellationToken::new());
    let run = Arc::new(run);
    let attempt = producer();
    for (run, producer) in [(None, Some(&attempt)), (Some(&run), None)] {
        assert!(Publisher::bind(run, producer).is_err());
    }
    let publisher = Publisher::bind(Some(&run), Some(&attempt)).expect("a recorded step");
    for (name, (path, value), kept) in [
        ("file", (path(), None), json!({"path": "/work/out"})),
        ("null", (None, Some(Value::Null)), Value::Null),
    ] {
        let source = PublicationSource::select(path, value).expect("one source");
        let named = PublicationName::new(name).expect("name");
        publisher
            .publish(&MemoryScope::default(), name, named, source)
            .await
            .expect("accepted");
        let last = run.publications(&attempt.step_id).pop().expect("kept");
        assert_eq!(
            last.publication.content,
            PublicationContent::Json { value: kept }
        );
    }
}
