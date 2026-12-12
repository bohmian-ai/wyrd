//! Agent actions and checks on the shared Skald Agent loop.
//!
//! [`AgentExecutor`] resolves each call's exact Agent and Prompt, binds the
//! call's explicit inputs to the Prompt placeholders, applies the per-call
//! execution route, attaches only the declared built-in tools, and runs
//! [`Agent::run_prompt_with_session`]. A step Agent returns data shaped by its Prompt's
//! response schema; a check Agent gets the same declared tools and
//! workspace and returns the closed [`Verdict`]. Nothing is cached between calls, so one executor runs
//! any number of distinct Agents, and no call can see another's media,
//! tools, or workspace.

use std::any::Any;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};
use skald_agent::{
    Agent, AgentError, Journal, ReviewOutputFn, SessionId, SessionMemory, WyrdGatewayCaller,
    agent_error_retryable, run_config_from_agent_run_config_spec,
};
use skald_prompt::Prompt;
use skald_providers::ProviderError;
use skald_runtime::{ProviderRegistry, SkaldRuntimeError};
use skald_spec::{MediaRef, PreparedSchemas, ProviderResponse, ResponseType, SharedSchema};
use wyrd_spec::card::agent::{AgentSpec, BuiltinTool, ExecutionRoute};
use wyrd_spec::card::verifier::pull_request::PULL_REQUEST_SOURCE;
use wyrd_spec::card::verifier::{Action, AgentCall, Check, InputSlot};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::{CardRef, InlineableRef};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, InputDeclaration, Locator, Producer, VERDICT_FORMAT, Verdict,
};

use super::tools::{AgentToolset, EvidenceReferences, ToolSession};
use super::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CallInput, CallValue, CheckExecutor,
    CheckOutput, EngineError, Position, VerdictTransformer, verdict_from,
};

/// Histogram of one Agent call's phases, seconds, labelled `phase`:
/// `resolve` (the Agent, its Prompt, and the route), `bind` (inputs and
/// citation slots into the Prompt), `run` (the Agent loop, its tools and model
/// calls), and, for a check, `verdict` (the answer against the Verdict format)
/// and `cite` (citations against reachable evidence). It is benchmark-only
/// timing: recorded only once [`wyrd_benchmark::install`] has run, so a build
/// without the `bench` feature never records or times it.
pub const AGENT_PHASE_DURATION_SECONDS: &str = "wyrd_verification_agent_phase_duration_seconds";

/// One benchmark-only Agent phase's start: `None` unless the benchmark
/// recorder is installed, so an ordinary build reads no clock.
fn phase_start() -> Option<std::time::Instant> {
    wyrd_benchmark::enabled().then(std::time::Instant::now)
}

/// Records the Agent `phase` begun at `started` into
/// [`AGENT_PHASE_DURATION_SECONDS`] and returns the next phase's start.
fn phase_end(
    phase: &'static str,
    started: Option<std::time::Instant>,
) -> Option<std::time::Instant> {
    let started = started?;
    let now = std::time::Instant::now();
    metrics::histogram!(AGENT_PHASE_DURATION_SECONDS, "phase" => phase)
        .record(now.duration_since(started).as_secs_f64());
    Some(now)
}

/// Resolves a registered Agent Card into its pure Agent spec.
#[async_trait]
pub trait AgentCardResolver: Send + Sync {
    /// Resolve an Agent Card reference.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an absent or non-Agent Card and
    /// [`BlockError::Retryable`] for a transient registry failure.
    async fn resolve(&self, agent_ref: &CardRef) -> Result<AgentSpec, BlockError>;
}

/// Resolves a registered Prompt Card into a runtime Skald Prompt.
#[async_trait]
pub trait PromptCardResolver: Send + Sync {
    /// Resolve a Prompt Card reference.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an absent or non-Prompt Card and
    /// [`BlockError::Retryable`] for a transient registry failure.
    async fn resolve(&self, prompt_ref: &CardRef) -> Result<Prompt, BlockError>;
}

/// Reads pinned original evidence as provider-native media.
///
/// The host owns storage and tenancy; it returns only content whose length,
/// digest, and sniffed format match the declaration and that has a native
/// provider media kind.
#[async_trait]
pub trait EvidenceReader: Send + Sync {
    /// Read `evidence` as inline provider-native media, with a guard holding
    /// the host resources the returned media's bytes take, such as their
    /// process memory charge. The Agent call keeps the guard until the bound
    /// Prompt that carries the media is dropped, on completion or
    /// cancellation. Copies made later by rendering and provider requests are
    /// the gateway's own buffers, which it accounts for itself.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for missing, unauthorized,
    /// mismatched, oversized, or non-native evidence,
    /// [`BlockError::Busy`] when the host cannot hold the media now, and [`BlockError::Retryable`] for a transient storage
    /// failure.
    async fn media(
        &self,
        evidence: &InputDeclaration,
    ) -> Result<(MediaRef, Box<dyn Any + Send + Sync>), BlockError>;

    /// Classify each of `citations`, whose slots the engine has already
    /// found reachable, against its slot's pinned original evidence: the
    /// rejection reason of each, in order, `None` for one that names a
    /// pinned slot and, when it has a locator, a location in it, and, when
    /// it has a quote, text occurring exactly once there
    /// ([`Citation::quote_rejection`]). A whole-source citation without a
    /// quote is never located.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] or [`BlockError::Busy`] when cited
    /// evidence cannot be read now; a known-invalid citation is a rejection
    /// reason, never an error.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError>;

    /// The inventory paths of exact Artifact `card` that `path` selects:
    /// that file, every file beneath that directory on `/` boundaries, or
    /// with `None` every file, in path order.
    ///
    /// [`VerificationEngine::run`](super::VerificationEngine::run) calls it
    /// for each fixed workspace attachment before admission. The default
    /// mounts no Artifact files.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an unreadable Card or a selection
    /// matching no file and [`BlockError::Retryable`] when the registry is
    /// unavailable.
    async fn select(
        &self,
        _card: &CardRef,
        _path: Option<&str>,
    ) -> Result<Vec<String>, BlockError> {
        Err(terminal("this host mounts no Artifact files"))
    }

    /// Admit an execution's whole pinned `evidence` against its declared
    /// `slots` before any block runs.
    ///
    /// `evidence` holds the caller's slots plus one undeclared slot per
    /// fixed Artifact attachment file; every admitted slot is citable. It is
    /// the run's one evidence backing: a reader that keeps it for later
    /// citations keeps an [`Arc::downgrade`] view, so the engine moves the
    /// evidence uncopied into its outcome once every block has settled.
    ///
    /// [`VerificationEngine::run`](super::VerificationEngine::run) calls it
    /// once, after its own slot validation, for checks only the host can
    /// make, such as a registered Artifact file's format and size or a
    /// combined input-file bound. The default admits everything.
    ///
    /// # Errors
    /// Returns [`EngineError::InputInvalid`] or [`EngineError::InputTooLarge`]
    /// for evidence the host refuses and [`EngineError::EvidenceUnavailable`]
    /// when it cannot decide now.
    async fn admit(
        &self,
        _slots: &BTreeMap<SlotName, InputSlot>,
        _evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Result<(), EngineError> {
        Ok(())
    }

    /// The exact sources this execution's tools read beyond its pinned
    /// evidence, each under the slot their issued references name.
    ///
    /// [`VerificationEngine::run`](super::VerificationEngine::run) adds them
    /// to the outcome's evidence once every block has settled, so a
    /// recorded citation of one keeps naming the exact original. The
    /// default reads none.
    fn consumed(&self) -> BTreeMap<SlotName, InputDeclaration> {
        BTreeMap::new()
    }
}

/// Runs Agent step actions and Agent requirement checks.
///
/// Built per execution with the accepted caller's gateway, evidence reader,
/// toolset, and route overrides; the provider registry serves native routes
/// only when no gateway is configured.
pub struct AgentExecutor {
    /// Providers for native routes outside server-controlled execution.
    providers: Arc<ProviderRegistry>,
    /// Registered Agent Cards.
    agents: Arc<dyn AgentCardResolver>,
    /// Registered Prompt Cards.
    prompts: Arc<dyn PromptCardResolver>,
    /// Native media reader; `None` refuses media placeholders.
    evidence: Option<Arc<dyn EvidenceReader>>,
    /// Governed gateway; when set, native routes are refused.
    gateway: Option<Arc<dyn WyrdGatewayCaller>>,
    /// Built-in tools for Agent calls; `None` refuses declared tools.
    toolset: Option<Arc<dyn AgentToolset>>,
    /// Whole-route replacements keyed by step or requirement ID.
    routes: BTreeMap<TaskId, ExecutionRoute>,
    /// Response and Verdict schema preparation, shared with the host's other
    /// executions when it lends one.
    schemas: Arc<PreparedSchemas>,
    /// Optional run journal recording shared Skald Agent events, including
    /// context accounting and compaction events.
    journal: Option<Arc<dyn Journal>>,
    /// Optional session store and execution scope prefix for persisting turns
    /// and compaction checkpoints across attempts of the same logical block.
    session: Option<(Arc<dyn SessionMemory>, String)>,
}

impl AgentExecutor {
    /// An executor resolving Cards through `agents` and `prompts` and
    /// dispatching native routes to `providers`.
    #[must_use]
    pub fn new(
        providers: Arc<ProviderRegistry>,
        agents: Arc<dyn AgentCardResolver>,
        prompts: Arc<dyn PromptCardResolver>,
    ) -> Self {
        Self {
            providers,
            agents,
            prompts,
            evidence: None,
            gateway: None,
            toolset: None,
            routes: BTreeMap::new(),
            schemas: Arc::default(),
            journal: None,
            session: None,
        }
    }

    /// Record shared Skald Agent loop events, including context accounting
    /// and compaction events, through `journal`.
    #[must_use]
    pub fn with_journal(mut self, journal: Arc<dyn Journal>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Persist Agent turns and compaction checkpoints in `session`, deriving
    /// a deterministic [`SessionId`] per logical step or check under `scope`
    /// so a recovered attempt resumes the same compacted continuation.
    #[must_use]
    pub fn with_session(
        mut self,
        session: Arc<dyn SessionMemory>,
        scope: impl Into<String>,
    ) -> Self {
        self.session = Some((session, scope.into()));
        self
    }

    /// Reuse `schemas` to prepare each call's narrowed response schema and
    /// declared Verdict format, so executions with unchanged schemas skip
    /// meta-validation and compilation. Every answer is still validated.
    #[must_use]
    pub fn with_prepared_schemas(mut self, schemas: Arc<PreparedSchemas>) -> Self {
        self.schemas = schemas;
        self
    }

    /// Read native media placeholders' evidence through `reader`.
    #[must_use]
    pub fn with_evidence(mut self, reader: Arc<dyn EvidenceReader>) -> Self {
        self.evidence = Some(reader);
        self
    }

    /// Serve every model call through the Wyrd gateway `caller`, refusing
    /// native routes, as server-hosted execution requires.
    #[must_use]
    pub fn with_wyrd_gateway(mut self, caller: Arc<dyn WyrdGatewayCaller>) -> Self {
        self.gateway = Some(caller);
        self
    }

    /// Bind Agent calls' declared built-ins through `toolset`.
    #[must_use]
    pub fn with_toolset(mut self, toolset: Arc<dyn AgentToolset>) -> Self {
        self.toolset = Some(toolset);
        self
    }

    /// Replace the declared route of each keyed step or requirement whole.
    #[must_use]
    pub fn with_route_overrides(mut self, routes: BTreeMap<TaskId, ExecutionRoute>) -> Self {
        self.routes = routes;
        self
    }

    /// Resolve the Agent and its Prompt, keeping each Card identity; an
    /// inline Agent is borrowed from the call, not copied.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a loader-only path reference and
    /// the resolvers' errors.
    async fn resolve<'a>(
        &self,
        agent: &'a InlineableRef<AgentSpec>,
    ) -> Result<Resolved<'a>, BlockError> {
        let spec = match agent {
            InlineableRef::Ref(card) => Cow::Owned(self.agents.resolve(card).await?),
            InlineableRef::Sibling { sibling } => return Err(unbound_sibling("Agent", sibling)),
            InlineableRef::Inline(spec) => Cow::Borrowed(&**spec),
            InlineableRef::Path(path) => return Err(unresolved_path("Agent", path)),
        };
        let prompt = match &spec.prompt {
            InlineableRef::Inline(prompt) => Prompt::from_native((**prompt).clone()),
            InlineableRef::Ref(card) => self.prompts.resolve(card).await?,
            InlineableRef::Sibling { sibling } => return Err(unbound_sibling("Prompt", sibling)),
            InlineableRef::Path(path) => return Err(unresolved_path("Prompt", path)),
        };
        Ok(Resolved {
            agent_ref: agent.as_card_ref().cloned(),
            prompt_ref: spec.prompt.as_card_ref().cloned(),
            prompt,
            spec,
        })
    }

    /// The call's effective route, refusing routes this host cannot serve.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a native route under a gateway or
    /// a gateway route without one.
    fn route(&self, id: &TaskId, declared: &ExecutionRoute) -> Result<ExecutionRoute, BlockError> {
        let route = self.routes.get(id).unwrap_or(declared).clone();
        match (&route, &self.gateway) {
            (ExecutionRoute::WyrdGateway { .. }, Some(_)) | (ExecutionRoute::Native {}, None) => {
                Ok(route)
            }
            (ExecutionRoute::WyrdGateway { .. }, None) => Err(terminal(
                "the Agent routes through the Wyrd gateway, which this host is not configured with",
            )),
            (ExecutionRoute::Native {}, Some(_)) => Err(terminal(
                "server-hosted Agent calls refuse a native route; declare a wyrd_gateway route",
            )),
        }
    }

    /// Bind `inputs` to the placeholders of `prompt`, the call's own copy,
    /// returning it with its text variables and the guards of the media it
    /// binds, which must outlive every use of the bound copy.
    ///
    /// Input keys must equal the Prompt's text and media placeholders. JSON
    /// strings render raw and other JSON as JSON text; evidence binds as
    /// provider-native media, which Skald checks against the placeholder kind.
    /// Non-empty `slots` narrow the copy's Verdict citation slots, so the
    /// provider and the Agent's validation admit only the reachable ones;
    /// the prepared schemas reuse an earlier narrowing to the same slots.
    /// With `by_reference` the copy instead cites tool-read evidence by
    /// reference and the original sources of `inputs`, the check's own
    /// prompt, directly ([`Verdict::cite_by_reference`]), and the declared
    /// Verdict schema the resolved answer decodes against is returned
    /// beside it.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a placeholder mismatch, evidence
    /// bound to text or JSON bound to media, a media kind the placeholder
    /// does not accept, a missing evidence reader, or a narrowed schema its
    /// provider rejects, plus the reader's errors.
    async fn bind(
        &self,
        prompt: Prompt,
        inputs: &BTreeMap<String, CallInput>,
        slots: &BTreeSet<SlotName>,
        by_reference: bool,
    ) -> Result<Bound, BlockError> {
        let mut bound = prompt.into_native();
        let placeholders: BTreeSet<&str> = bound
            .variables
            .iter()
            .chain(&bound.media_variables)
            .map(String::as_str)
            .collect();
        if placeholders != inputs.keys().map(String::as_str).collect() {
            return Err(terminal("Agent inputs must match the Prompt placeholders"));
        }
        let mut vars = Vec::new();
        let mut media_guards = Vec::new();
        for (name, input) in inputs {
            let is_media = bound.media_variables.contains(name);
            match (&input.value, is_media) {
                (CallValue::Json(value), false) => vars.push((name.clone(), render(value))),
                (CallValue::Evidence(evidence), true) => {
                    let reader = self
                        .evidence
                        .as_ref()
                        .ok_or_else(|| terminal("media inputs need an evidence reader"))?;
                    let (media, guard) = reader.media(evidence).await?;
                    media_guards.push(guard);
                    bound
                        .bind_media_mut(name, &media)
                        .map_err(|error| BlockError::Terminal {
                            reason: format!("media placeholder {name}: {error}"),
                        })?;
                }
                (CallValue::Json(_), true) => {
                    return Err(BlockError::Terminal {
                        reason: format!("media placeholder {name} needs a media input"),
                    });
                }
                (CallValue::Evidence(_), false) => {
                    return Err(BlockError::Terminal {
                        reason: format!("text placeholder {name} cannot bind media"),
                    });
                }
                (CallValue::Publication { .. } | CallValue::Publications { .. }, _) => {
                    return Err(terminal("publications mount only in a workspace"));
                }
            }
        }
        let mut verdict_schema = None;
        if by_reference {
            verdict_schema = ResponseType::schema(&bound.request).map(|(_, schema)| schema.clone());
            let prompted: BTreeSet<SlotName> = inputs
                .values()
                .flat_map(|input| input.sources.iter().cloned())
                .collect();
            let names: Vec<&str> = prompted.iter().map(SlotName::as_str).collect();
            let edit = format!("verdict-references:{}", names.join(","));
            bound
                .edit_response_schema_mut(&self.schemas, &edit, |schema| {
                    Verdict::cite_by_reference(schema, &prompted);
                })
                .map_err(|error| BlockError::Terminal {
                    reason: format!("the Verdict cannot cite by reference: {error}"),
                })?;
        } else if !slots.is_empty() {
            // Slot names are identifiers, so the joined set names it exactly.
            let names: Vec<&str> = slots.iter().map(SlotName::as_str).collect();
            let edit = format!("verdict-slots:{}", names.join(","));
            bound
                .edit_response_schema_mut(&self.schemas, &edit, |schema| {
                    Verdict::restrict_slots(schema, slots);
                })
                .map_err(|error| BlockError::Terminal {
                    reason: format!("the Verdict citation slots cannot be narrowed: {error}"),
                })?;
        }
        Ok(Bound {
            prompt: Prompt::from_native(bound),
            vars,
            media_guards,
            verdict_schema,
        })
    }

    /// Run the Agent `call` of `block` and return its raw run plus
    /// provenance.
    ///
    /// The run uses `block`'s inputs, workspace, deadline, and tool-call
    /// records. `role` carries a step's producing attempt or a check's
    /// reachable citation slots; see [`Role`].
    ///
    /// Steps and checks get exactly their declared built-ins from the
    /// toolset, which holds the attempt's workspace until the run ends. Every
    /// call is recorded in `calls` and spends its allowance; at most the
    /// Agent's effective tool concurrency cap of operations other than
    /// `code.run` run at once across direct and nested calls. A session stop
    /// ends the invocation at once: the loop is raced against it and dropped
    /// with any sibling tool calls still pending, so no further model call or
    /// tool result follows.
    ///
    /// # Errors
    /// Returns resolution, binding, route, tool, and run failures as
    /// [`BlockError`]s, [`BlockError::Busy`] when the workspace or a tool is
    /// refused process capacity, and a terminal
    /// `WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED` failure once a request
    /// comes after the invocation's allowance is spent.
    ///
    /// # Panics
    /// Never panics: the loop stops before completing only once the session
    /// stops, and a stopped session returns its error first.
    async fn invoke<B: Sync>(
        &self,
        block: &BlockCall<'_, B>,
        call: &AgentCall,
        role: &Role<'_>,
    ) -> Result<Invoked, BlockError> {
        let started = phase_start();
        let BlockCall {
            id,
            inputs,
            workspace,
            deadline,
            tool_calls: calls,
            ..
        } = block;
        let resolved = self.resolve(&call.agent).await?;
        let route = self.route(id, &resolved.spec.execution_route)?;
        let declared = resolved
            .spec
            .builtin_tools()
            .map_err(|reason| BlockError::Terminal { reason })?;
        let sources = resolved
            .spec
            .mcp_selections()
            .map_err(|reason| BlockError::Terminal { reason })?;
        if declared.is_empty() && !call.workspace.is_empty() {
            return Err(terminal("a workspace needs a filesystem or code tool"));
        }
        let (slots, producer, verdict, required) = match role {
            Role::Step(producer) => (&BTreeSet::new(), Some(producer), false, false),
            Role::Check {
                slots,
                verdict,
                required,
            } => (*slots, None, *verdict, *required),
        };
        // A named-Verdict check that searches or reads its workspace cites
        // the evidence its tools returned, by the reference issued with it;
        // a raw schema keeps its authored citation contract.
        let by_reference = verdict
            && resolved.prompt.native().named_format() == Some(VERDICT_FORMAT)
            && ((!call.workspace.is_empty()
                && declared
                    .iter()
                    .any(|tool| matches!(tool, BuiltinTool::FsSearch | BuiltinTool::FsRead)))
                || declared.contains(&BuiltinTool::ArtifactsOpen));
        let started = phase_end("resolve", started);
        let Bound {
            prompt,
            vars,
            media_guards,
            verdict_schema,
        } = self
            .bind(resolved.prompt, inputs, slots, by_reference)
            .await?;
        let started = phase_end("bind", started);
        let session = if declared.is_empty() && sources.is_empty() {
            None
        } else {
            let toolset = self
                .toolset
                .as_ref()
                .ok_or_else(|| terminal("this host provides no built-in tools"))?;
            let session = toolset
                .open(id, workspace, *deadline, &declared, &sources, producer)
                .await?;
            session.register_with(calls);
            Some(session)
        };
        let run_config = run_config_from_agent_run_config_spec(&resolved.spec.run_config);
        let tools = match &session {
            Some(session) => session.resolve(
                &declared,
                calls,
                run_config.tool_concurrency_cap.unwrap_or(8),
            )?,
            None => Vec::new(),
        };
        let prompt = Arc::new(prompt);
        let mut agent = Agent::from_resolved(id.as_str(), Arc::clone(&prompt))
            .with_prepared_schemas(Arc::clone(&self.schemas))
            .with_tools(tools)
            .with_run_config(run_config)
            .with_execution_route(route.clone());
        if let Some(caller) = &self.gateway {
            agent = agent.with_gateway_caller(Arc::clone(caller));
        }
        if let Some(journal) = &self.journal {
            agent = agent.with_journal(Arc::clone(journal));
        }
        let session_id = if let Some((memory, scope)) = &self.session {
            agent = agent.with_session(Arc::clone(memory));
            Some(block_session_id(scope, block))
        } else {
            None
        };
        if let Some(session) = &session {
            agent = agent.before_model(session.halt_before_model());
        }
        if verdict {
            agent = agent.review_output(citation_review(
                self.evidence.clone(),
                session.as_ref().and_then(ToolSession::references).cloned(),
                Arc::new(slots.clone()),
                required,
            ));
        }
        let borrowed: Vec<(&str, &str)> = vars
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let run = agent.run_prompt_with_session(&self.providers, &prompt, &borrowed, session_id);
        let run = match &session {
            Some(session) => tokio::select! {
                run = run => Some(run),
                () = session.halt_raised() => None,
            },
            None => Some(run.await),
        };
        if let Some(error) = session.as_ref().and_then(ToolSession::halted) {
            return Err(error);
        }
        let mut run = run
            .expect("the loop only stops early for a stopped session")
            .map_err(block_error)?;
        let consumed = if by_reference {
            // The references expire with the session, so they resolve first.
            resolve_references(
                run.structured_output.as_mut(),
                session.as_ref().and_then(ToolSession::references),
            )?
        } else {
            BTreeSet::new()
        };
        drop(session);
        phase_end("run", started);
        Ok(Invoked {
            structured: run.structured_output,
            text: run.output,
            prompt,
            final_response: run.final_response,
            verdict_schema,
            consumed,
            _media_guards: media_guards,
            provenance: CallProvenance::Agent {
                agent: resolved.agent_ref,
                prompt: resolved.prompt_ref,
                route,
            },
        })
    }
}

#[async_trait]
impl ActionExecutor for AgentExecutor {
    /// Run an Agent step action and return its output data.
    ///
    /// The Agent loop validates structured output against the Prompt's
    /// response schema; a text Prompt's answer is returned as a JSON string.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a non-Agent action, plus
    /// [`Self::invoke`] failures.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        let Action::Agent(agent) = call.block else {
            return Err(terminal("the Agent executor runs only Agent actions"));
        };
        let invoked = self
            .invoke(&call, agent, &Role::Step(call.producer()))
            .await?;
        let output = invoked
            .structured
            .map_or(Value::String(invoked.text), Value::Object);
        Ok(ActionOutput {
            output: output.into(),
            provenance: Some(invoked.provenance),
        })
    }
}

#[async_trait]
impl CheckExecutor for AgentExecutor {
    /// Run an Agent check and return its Verdict: as the Agent authored it,
    /// or, for a check declaring a `verdict_transform`, converted from the
    /// run's typed decision response with the selected answer as the actual
    /// value. The engine validates citations either way.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a non-Agent check, a step-position
    /// call, an answer [`verdict_from`] refuses against the Prompt's
    /// declared format, or one [`VerdictTransformer::apply`] refuses, plus
    /// [`Self::invoke`] failures.
    async fn execute(&self, call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        let Check::Agent(agent) = call.block else {
            return Err(terminal("the Agent executor runs only Agent checks"));
        };
        if call.position == Position::Step {
            return Err(terminal("an Agent check cannot run in step position"));
        }
        let reachable: BTreeSet<SlotName> = call
            .inputs
            .values()
            .chain(call.workspace.values())
            .flat_map(|input| input.sources.iter().cloned())
            .collect();
        let invoked = self
            .invoke(
                &call,
                &agent.call,
                &Role::Check {
                    slots: &reachable,
                    verdict: agent.verdict_transform.is_none(),
                    required: agent.citations_required,
                },
            )
            .await?;
        if let Some(policy) = &agent.verdict_transform {
            let response = invoked
                .final_response
                .as_deref()
                .ok_or_else(|| terminal("the check Agent returned no decision response"))?;
            let started = phase_start();
            let (verdict, actual) =
                VerdictTransformer::new(policy, &invoked.prompt.native().request)
                    .apply(response)?;
            phase_end("verdict", started);
            return Ok(CheckOutput {
                verdict,
                actual: Some(actual),
                detail: None,
                provenance: Some(invoked.provenance),
                consumed: invoked.consumed,
            });
        }
        let answer = invoked
            .structured
            .ok_or_else(|| terminal("the check Agent returned no structured Verdict"))?;
        let schema = match (
            &invoked.verdict_schema,
            &invoked.prompt.native().response_type,
        ) {
            (Some(declared), _) => declared,
            (None, ResponseType::JsonSchema { schema, .. }) => schema,
            (None, _) => {
                return Err(terminal(
                    "the check Agent's Prompt declares no Verdict format",
                ));
            }
        };
        let started = phase_start();
        let verdict = verdict_from(&self.schemas, schema, Value::Object(answer))?;
        phase_end("verdict", started);
        Ok(CheckOutput {
            verdict,
            actual: None,
            detail: None,
            provenance: Some(invoked.provenance),
            consumed: invoked.consumed,
        })
    }
}

/// An Agent and Prompt resolved for one call.
struct Resolved<'a> {
    /// The Agent body, borrowed when the call declares it inline.
    spec: Cow<'a, AgentSpec>,
    /// The Agent Card, when referenced.
    agent_ref: Option<CardRef>,
    /// The runtime Prompt.
    prompt: Prompt,
    /// The Prompt Card, when referenced.
    prompt_ref: Option<CardRef>,
}

/// What one Agent call is invoked as.
enum Role<'a> {
    /// A step action: the attempt the toolset attributes publications to.
    Step(Producer),
    /// A check: the citation slots its Verdict may cite, narrowed by
    /// [`AgentExecutor::bind`] when non-empty, and whether the Agent
    /// authors the Verdict rather than a `verdict_transform` deriving it.
    Check {
        /// Reachable citation slots.
        slots: &'a BTreeSet<SlotName>,
        /// The Agent answers the Verdict itself.
        verdict: bool,
        /// The check requires an accepted citation.
        required: bool,
    },
}

/// The result of one Agent run.
struct Invoked {
    /// Structured output of a structured Prompt.
    structured: Option<Map<String, Value>>,
    /// The final text answer.
    text: String,
    /// The bound Prompt that ran.
    prompt: Arc<Prompt>,
    /// The typed native response the run ended with, shared with the run.
    final_response: Option<Arc<ProviderResponse>>,
    /// The declared Verdict schema of a check citing by reference, whose
    /// resolved answer decodes against it rather than the reference form.
    verdict_schema: Option<SharedSchema>,
    /// The slots of the references the answer's citations resolved to.
    consumed: BTreeSet<SlotName>,
    /// Guards of the media `prompt` carries, released with it.
    _media_guards: Vec<Box<dyn Any + Send + Sync>>,
    /// Agent, Prompt, and effective route.
    provenance: CallProvenance,
}

/// One call's Prompt copy with its inputs bound.
struct Bound {
    /// The bound copy.
    prompt: Prompt,
    /// Text placeholder values.
    vars: Vec<(String, String)>,
    /// Guards of the bound media, held while the copy is in use.
    media_guards: Vec<Box<dyn Any + Send + Sync>>,
    /// The declared Verdict schema, when the copy cites by reference.
    verdict_schema: Option<SharedSchema>,
}

/// Replace each `{reference}` citation of a reference-citing check's
/// `answer` with the canonical citation `references` issued under it, in
/// the declared form, a whole-source citation spelling its `null` locator,
/// and return the slots those citations name.
///
/// Anything that is not a reference object is left for the declared schema
/// to refuse. An issued reference names a passage this attempt's own tools
/// showed it, so its slot is evidence the check reached, even one its
/// bindings did not supply, such as an Artifact original it discovered and
/// opened.
///
/// # Errors
/// Returns [`BlockError::Terminal`], which makes the requirement
/// inconclusive, for a reference this attempt's tools did not issue, such
/// as an invented, another attempt's, or an expired one. The reason never
/// echoes it, since it is model output.
fn resolve_references(
    answer: Option<&mut Map<String, Value>>,
    references: Option<&EvidenceReferences>,
) -> Result<BTreeSet<SlotName>, BlockError> {
    let mut consumed = BTreeSet::new();
    let Some(citations) = answer
        .and_then(|answer| answer.get_mut("citations"))
        .and_then(Value::as_array_mut)
    else {
        return Ok(consumed);
    };
    for citation in citations {
        let Some(reference) = citation.get("reference").and_then(Value::as_str) else {
            continue;
        };
        let resolved = references
            .and_then(|references| references.resolve(reference))
            .ok_or_else(|| {
                terminal("the check response cites a reference its evidence tools did not return")
            })?;
        let locator = resolved
            .locator
            .as_ref()
            .map_or(Value::Null, |locator| serde_json::json!(locator));
        let quote = citation.get("quote").cloned().unwrap_or(Value::Null);
        *citation = serde_json::json!({"slot": resolved.slot, "locator": locator, "quote": quote});
        consumed.insert(resolved.slot);
    }
    Ok(consumed)
}

/// The rejection reason of each of `citations`, in order, `None` for an
/// accepted one: its slot must be one of `sources`, the original evidence
/// the check reaches, and its locator and quote must name a location and
/// text there. A [`PULL_REQUEST_SOURCE`] citation is located only by a JSON
/// pointer into `pull_request`, the execution's retained extraction, and
/// any other through `evidence` when a reader is installed. A whole-source
/// citation without a quote is never located, and each citation is
/// classified on its own.
///
/// # Errors
/// Returns the reader's [`BlockError::Retryable`] or [`BlockError::Busy`]
/// when cited evidence cannot be read now, never a rejection.
pub(super) async fn citation_reasons(
    evidence: Option<&dyn EvidenceReader>,
    citations: &[Citation],
    sources: &BTreeSet<SlotName>,
    pull_request: Option<&Value>,
) -> Result<Vec<Option<String>>, BlockError> {
    let mut reasons = Vec::with_capacity(citations.len());
    let mut pinned = Vec::new();
    for (at, citation) in citations.iter().enumerate() {
        let reason = if !sources.contains(&citation.slot) {
            Some(format!(
                "slot {} is not evidence this check reaches",
                citation.slot
            ))
        } else if let Some(extraction) =
            pull_request.filter(|_| citation.slot.as_str() == PULL_REQUEST_SOURCE)
        {
            let cited = match &citation.locator {
                None => Ok(None),
                Some(Locator::JsonPointer(pointer)) => extraction
                    .pointer(pointer)
                    .map(Some)
                    .ok_or_else(|| format!("slot {PULL_REQUEST_SOURCE} has no location {pointer}")),
                Some(_) => Err(format!(
                    "slot {PULL_REQUEST_SOURCE} is located only by json_pointer"
                )),
            };
            match (cited, citation.quote.as_deref()) {
                (Err(reason), _) => Some(reason),
                (Ok(_), None) => None,
                // A quote is matched in the string its pointer names.
                (Ok(cited), Some(quote)) => citation.quote_rejection(
                    cited
                        .and_then(Value::as_str)
                        .map_or(0, |text| Citation::occurrences(text, quote)),
                ),
            }
        } else {
            pinned.push(at);
            None
        };
        reasons.push(reason);
    }
    if let Some(reader) = evidence.filter(|_| !pinned.is_empty()) {
        let asked: Vec<&Citation> = pinned.iter().map(|&at| &citations[at]).collect();
        for (at, reason) in pinned.iter().zip(reader.validate(&asked).await?) {
            reasons[*at] = reason;
        }
    }
    Ok(reasons)
}

/// Opening of the one correction turn a check's refused citations get.
const CITATION_CORRECTION: &str = "Some citations in your previous answer were not accepted. \
    Reply again with the complete answer in the same format, changing only the citations listed \
    below: correct each one or remove it. A quote must be copied exactly from the cited location \
    and occur there once; when it repeats, quote more of the surrounding text.";

/// The correction sent when a check requiring a citation answers without one.
const CITATION_REQUIRED: &str = "This check requires at least one citation of your evidence. \
    Reply again with the complete answer in the same format, citing the evidence that supports \
    the judgment.";

/// The reviewer of a check Agent's schema-valid Verdict: it refuses the
/// answer while any citation fails [`citation_reasons`] against `sources`
/// and the slots of the issued references it cites, or names a reference
/// `references` did not issue, and sends every refused
/// citation back in one correction, each by its index and reason, which
/// the Agent loop cuts only at its bound on a correction turn. With
/// `required` an answer citing nothing is sent back too. The correction
/// never repeats a reference, a quote, or evidence text.
///
/// It accepts what it cannot judge now, an answer whose citations are not
/// in the Verdict form, a [`PULL_REQUEST_SOURCE`] citation, and evidence
/// that cannot be read: the engine classifies the final answer again and
/// reports those.
fn citation_review(
    evidence: Option<Arc<dyn EvidenceReader>>,
    references: Option<EvidenceReferences>,
    sources: Arc<BTreeSet<SlotName>>,
    required: bool,
) -> ReviewOutputFn {
    Arc::new(move |_, answer| {
        let supplied = answer
            .get("citations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let (evidence, references, sources) =
            (evidence.clone(), references.clone(), Arc::clone(&sources));
        Box::pin(async move {
            if supplied.is_empty() {
                return required.then(|| CITATION_REQUIRED.to_owned());
            }
            let mut refused: Vec<(usize, String)> = Vec::new();
            let mut cited = Vec::new();
            // A slot an issued reference names is evidence this attempt reached.
            let mut reachable = BTreeSet::clone(&sources);
            for (at, value) in supplied.into_iter().enumerate() {
                let reference = value.get("reference").and_then(Value::as_str);
                let citation = match reference {
                    Some(reference) => references
                        .as_ref()
                        .and_then(|references| references.resolve(reference))
                        .inspect(|resolved| {
                            reachable.insert(resolved.slot.clone());
                        })
                        .map(|resolved| Citation {
                            quote: value
                                .get("quote")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            ..resolved
                        }),
                    None => Some(serde_json::from_value::<Citation>(value).ok()?),
                };
                match citation {
                    // ponytail: pull-request citations are judged only after
                    // the loop; pass the extraction here if they need repair.
                    Some(citation) if citation.slot.as_str() == PULL_REQUEST_SOURCE => {}
                    Some(citation) => cited.push((at, citation)),
                    None => refused.push((
                        at,
                        "the reference was not returned by fs.read, fs.search, or artifacts.open \
                         in this run"
                            .to_owned(),
                    )),
                }
            }
            let (indexes, citations): (Vec<usize>, Vec<Citation>) = cited.into_iter().unzip();
            let reasons = citation_reasons(evidence.as_deref(), &citations, &reachable, None)
                .await
                .ok()?;
            refused.extend(
                indexes
                    .into_iter()
                    .zip(reasons)
                    .filter_map(|(at, reason)| Some((at, reason?))),
            );
            if refused.is_empty() {
                return None;
            }
            refused.sort_by_key(|(at, _)| *at);
            let mut lines = vec![CITATION_CORRECTION.to_owned()];
            lines.extend(
                refused
                    .iter()
                    .map(|(at, reason)| format!("- citations[{at}]: {reason}")),
            );
            Some(lines.join("\n"))
        })
    })
}

/// The stable code of a server that cannot take the call now.
const SERVER_UNAVAILABLE: &str = "WYRD_SERVER_503_SERVICE_UNAVAILABLE";

/// Classify an Agent run failure.
///
/// Provider answers follow the shared Agent classification and expose only a
/// gateway problem's stable code and message or a provider's stable code,
/// never a provider body. A runtime failure with no provider answer, such as
/// an unregistered provider, may clear on retry. Structured output still
/// invalid when the Agent's iteration budget ran out carries its stable code
/// and schema locations only. It is terminal, like every non-provider
/// failure except an Agent timeout. A gateway answering
/// [`SERVER_UNAVAILABLE`] is the serving process draining, shedding load, or
/// still loading the tenant's gateway configuration, so the block is
/// [`BlockError::Busy`] and its execution runs again later instead of being
/// judged.
#[must_use]
pub fn block_error(error: AgentError) -> BlockError {
    if let AgentError::Provider(SkaldRuntimeError::Provider {
        source: ProviderError::RemoteProblem(problem),
        ..
    }) = &error
        && problem.code == SERVER_UNAVAILABLE
    {
        return BlockError::Busy {
            reason: format!("{}: {}", problem.code, problem.message),
        };
    }
    let reason = match &error {
        AgentError::Provider(SkaldRuntimeError::Provider {
            source: ProviderError::RemoteProblem(problem),
            ..
        }) => format!("{}: {}", problem.code, problem.message),
        AgentError::Provider(SkaldRuntimeError::Provider { source, .. }) => {
            format!("provider failure {}", source.code())
        }
        AgentError::StructuredOutputInvalid { .. } => {
            format!("{}: {error}", WyrdError::from(&error).code())
        }
        AgentError::ContextOverflow { .. }
        | AgentError::ContextAccountingUnsupported { .. }
        | AgentError::ContextCompactionFailed { .. } => {
            format!("{}: {error}", error.code())
        }
        other => other.to_string(),
    };
    let retryable = match &error {
        AgentError::Provider(SkaldRuntimeError::Provider { .. }) | AgentError::Timeout { .. } => {
            agent_error_retryable(&error)
        }
        AgentError::Provider(_) => true,
        _ => false,
    };
    if retryable {
        BlockError::Retryable { reason }
    } else {
        BlockError::Terminal { reason }
    }
}

/// A terminal error with fixed `reason`.
fn terminal(reason: &str) -> BlockError {
    BlockError::Terminal {
        reason: reason.to_owned(),
    }
}

/// The refusal of a path reference the loader should have resolved.
fn unresolved_path(kind: &str, path: &std::path::Path) -> BlockError {
    BlockError::Terminal {
        reason: format!(
            "WYRD_REGISTRY_400_UNRESOLVED_PATH_REF: {kind} path `{}` must be resolved by the loader",
            path.display()
        ),
    }
}

/// The terminal refusal for a declaration-only sibling reaching execution,
/// which runs only registered specs whose siblings declaration replaced.
fn unbound_sibling(kind: &str, sibling: &wyrd_spec::reference::SiblingRef) -> BlockError {
    BlockError::Terminal {
        reason: format!(
            "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY: {kind} sibling {sibling} must be registered before execution"
        ),
    }
}

/// Render a JSON value as Prompt text: strings raw, anything else as JSON.
pub(crate) fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Derive the deterministic [`SessionId`] for one logical block invocation
/// under `scope`, independent of `attempt` so retries and recovery resume
/// the same persisted continuation.
fn block_session_id<B>(scope: &str, block: &BlockCall<'_, B>) -> SessionId {
    let kind = match block.position {
        Position::Step => Cow::Borrowed("step"),
        Position::StepCheck { step } => Cow::Owned(format!("step_check:{}", step.as_str())),
        Position::VerifierCheck => Cow::Borrowed("verifier_check"),
    };
    let item = block
        .item_index
        .map_or_else(|| "-".to_owned(), |index| index.to_string());
    let iteration = block
        .iteration_index
        .map_or_else(|| "-".to_owned(), |index| index.to_string());
    SessionId::new(format!(
        "{scope}:{kind}:{}:{item}:{iteration}",
        block.id.as_str()
    ))
}

#[cfg(test)]
mod tests {
    use skald_providers::RemoteProblem;
    use skald_spec::ProviderName;

    use super::*;

    /// An Agent failure carrying the gateway problem `code`.
    fn gateway_problem(code: &str, status: u16) -> AgentError {
        AgentError::Provider(SkaldRuntimeError::from_provider(
            ProviderName::OpenAi,
            ProviderError::RemoteProblem(Box::new(RemoteProblem {
                code: code.to_owned(),
                status,
                message: "gateway configuration is loading; retry shortly".to_owned(),
                field: None,
                remediation: String::new(),
            })),
        ))
    }

    /// A gateway that cannot serve the call yet makes the block busy, so the
    /// execution runs again instead of judging it; a capacity refusal keeps
    /// the shared retry classification.
    ///
    /// # Panics
    /// Panics when an unavailable gateway is not busy, a capacity refusal is
    /// not retryable, or a permission refusal is not terminal.
    #[test]
    fn unavailable_gateway_is_busy_and_other_problems_are_classified() {
        assert_eq!(
            block_error(gateway_problem(SERVER_UNAVAILABLE, 503)),
            BlockError::Busy {
                reason: "WYRD_SERVER_503_SERVICE_UNAVAILABLE: \
                         gateway configuration is loading; retry shortly"
                    .to_owned()
            }
        );
        assert!(matches!(
            block_error(gateway_problem("WYRD_GATEWAY_429_LIMIT_EXCEEDED", 429)),
            BlockError::Retryable { .. }
        ));
        assert!(matches!(
            block_error(gateway_problem("WYRD_PERMISSION_403_DENIED_RBAC", 403)),
            BlockError::Terminal { .. }
        ));
    }

    /// Context budget overflow, unsupported context accounting, and failed
    /// compaction are terminal block failures carrying their stable codes so
    /// the verification engine never retries them as transient provider errors.
    ///
    /// # Panics
    /// Panics when any context error is retryable or drops its stable code.
    #[test]
    fn context_errors_are_terminal_with_stable_codes() {
        let cases = [
            (
                AgentError::ContextOverflow {
                    agent: "judge".to_owned(),
                    input_tokens: 1_100,
                    reserved_output_tokens: 100,
                    total_tokens: 1_200,
                    max_context_tokens: 1_000,
                },
                "SKALD_AGENT_413_CONTEXT_OVERFLOW",
            ),
            (
                AgentError::ContextAccountingUnsupported {
                    agent: "judge".to_owned(),
                    detail: "unsupported dialect".to_owned(),
                },
                "SKALD_AGENT_422_CONTEXT_ACCOUNTING_UNSUPPORTED",
            ),
            (
                AgentError::ContextCompactionFailed {
                    agent: "judge".to_owned(),
                    detail: "compacted request still exceeds budget".to_owned(),
                },
                "SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED",
            ),
        ];

        for (error, expected_code) in cases {
            let mapped = block_error(error);
            assert!(
                !mapped.is_retryable(),
                "{expected_code} must not be retryable"
            );
            match mapped {
                BlockError::Terminal { reason } => {
                    assert!(
                        reason.starts_with(expected_code),
                        "expected {expected_code} prefix in {reason}"
                    );
                }
                other => panic!("expected Terminal for {expected_code}, got {other:?}"),
            }
        }
    }

    /// A quote in a retained pull-request string is counted as in any other
    /// evidence: text starting twice there, overlapping itself, is repeated.
    ///
    /// # Panics
    /// Panics when the overlapping quote is accepted or the unique one
    /// refused.
    #[tokio::test]
    async fn pull_request_quotes_count_overlapping_occurrences() {
        let slot = SlotName::new(PULL_REQUEST_SOURCE).expect("slot");
        let quoting = |quote: &str| Citation {
            slot: slot.clone(),
            locator: Some(Locator::JsonPointer("/title".to_owned())),
            quote: Some(quote.to_owned()),
        };

        let reasons = citation_reasons(
            None,
            &[quoting("ana"), quoting("ban")],
            &BTreeSet::from([slot.clone()]),
            Some(&serde_json::json!({"title": "banana"})),
        )
        .await
        .expect("retained values are always readable");

        assert!(
            matches!(&reasons[..], [Some(reason), None] if reason.contains("more than once")),
            "{reasons:?}"
        );
    }
}
