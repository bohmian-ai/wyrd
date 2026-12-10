//! User-facing Skald agent with card-authoring lifecycle projection.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use skald_prompt::Prompt;
use skald_spec::{PreparedSchemas, Prompt as PromptSpec};
use skald_tool::{AgentTool, ToolError, ToolResolver};
use wyrd_spec::{
    AgentCard, AgentRunConfigSpec, AgentSpec, CardMetadata, ExecutionRoute, ToolSource,
    card::verifier::VerificationBinding,
    envelope::CardKind,
    error::WyrdError,
    metadata::{Annotations, Labels},
    reference::{CardRef, InlineableRef},
};

use crate::callbacks::{
    AfterAgentFn, AfterModelFn, AfterToolFn, BeforeAgentFn, BeforeModelFn, BeforeToolFn,
    ReviewOutputFn,
};
use crate::card_error::AgentCardError;
use crate::error::{AgentError, AgentResult};
use crate::gateway::{WyrdGatewayCaller, wyrd_gateway_registry};
use crate::journal::{Journal, NoopJournal};
use crate::run::{AgentRun, RunConfig};
use crate::session::{NoSession, SessionMemory};

/// Wire form for a durable Agent Card.
pub type AgentWire = AgentCard;

/// Resolves durable prompt references into runtime prompts.
pub trait PromptResolver: Send + Sync {
    /// Resolve a prompt reference into a runtime prompt.
    ///
    /// # Errors
    /// Returns a Wyrd error when a referenced Prompt Card cannot be resolved.
    fn resolve(&self, prompt_ref: &InlineableRef<PromptSpec>) -> Result<Prompt, WyrdError>;
}

impl<T: PromptResolver + ?Sized> PromptResolver for &T {
    fn resolve(&self, prompt_ref: &InlineableRef<PromptSpec>) -> Result<Prompt, WyrdError> {
        (**self).resolve(prompt_ref)
    }
}

/// Process-local prompt resolver used by tests and local YAML loading.
#[derive(Debug, Default)]
pub struct LocalPromptResolver;

impl PromptResolver for LocalPromptResolver {
    /// Resolve an inline Prompt as authored and an exact external or sibling
    /// reference from the process-local registry. A versionless sibling has
    /// no version to look up here; declaration selects it.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdError::RegistryUnresolvedDependency`] for a versionless
    /// sibling, a validation error when the registry lock is poisoned,
    /// [`AgentCardError::PromptCardNotFound`] for an unregistered reference,
    /// and the unresolved-path error for a `Path` the loader did not rewrite.
    fn resolve(&self, prompt_ref: &InlineableRef<PromptSpec>) -> Result<Prompt, WyrdError> {
        match prompt_ref {
            InlineableRef::Inline(prompt) => Ok(Prompt::from_native((**prompt).clone())),
            InlineableRef::Ref(_) | InlineableRef::Sibling { .. } => {
                let Some(card_ref) = exact_prompt_ref(prompt_ref) else {
                    return Err(WyrdError::RegistryUnresolvedDependency {
                        message: "a versionless sibling Prompt resolves only during declaration"
                            .to_owned(),
                        details: serde_json::json!({"field": "prompt"}),
                    });
                };
                let card_ref = &card_ref;
                prompt_registry()
                    .read()
                    .map_err(|error| {
                        WyrdError::from(AgentCardError::validation(format!(
                            "Agent prompt registry lock poisoned: {error}"
                        )))
                    })?
                    .get(&prompt_key(card_ref))
                    .map(|prompt| prompt.as_ref().clone())
                    .ok_or_else(|| {
                        AgentCardError::PromptCardNotFound {
                            card_ref: card_ref.clone(),
                        }
                        .into()
                    })
            }
            InlineableRef::Path(_) => Err(unresolved_prompt_path_error()),
        }
    }
}

/// Return the process-local prompt resolver.
#[must_use]
pub fn default_prompt_resolver() -> &'static LocalPromptResolver {
    static RESOLVER: LocalPromptResolver = LocalPromptResolver;
    &RESOLVER
}

/// Register a prompt in the local Agent prompt resolver.
///
/// # Errors
/// Returns validation errors when the reference is not a Prompt Card reference.
/// Register a prompt under a `CardRef` for resolution by `Agent::try_from_ref`.
///
/// This registry is process-global and is not tenant-isolated. It is intended
/// for single-process, single-tenant use only. In multi-tenant or multi-user
/// processes, callers are responsible for ensuring no cross-tenant interference.
pub fn register_prompt_card(card_ref: &CardRef, prompt: Prompt) -> Result<(), WyrdError> {
    if card_ref.kind != CardKind::Prompt {
        return Err(
            AgentCardError::validation("prompt registry accepts only Prompt Card refs").into(),
        );
    }
    let mut registry = prompt_registry().write().map_err(|error| {
        WyrdError::from(AgentCardError::validation(format!(
            "Agent prompt registry lock poisoned: {error}"
        )))
    })?;
    registry.insert(prompt_key(card_ref), Arc::new(prompt));
    Ok(())
}

/// Remove all entries from the process-global Agent prompt resolver registry.
///
/// See [`register_prompt_card`] for isolation constraints.
pub fn clear_prompt_card_registry() {
    if let Ok(mut registry) = prompt_registry().write() {
        registry.clear();
    }
}

/// Callback bundle for a live agent.
#[derive(Clone, Default)]
pub struct AgentCallbacks {
    /// Callbacks fired before the agent run begins.
    pub before_agent: Vec<BeforeAgentFn>,
    /// Callbacks fired after the agent run completes.
    pub after_agent: Vec<AfterAgentFn>,
    /// Callbacks fired before provider model calls.
    pub before_model: Vec<BeforeModelFn>,
    /// Callbacks fired after provider model calls.
    pub after_model: Vec<AfterModelFn>,
    /// Callbacks fired before tool invocations.
    pub before_tool: Vec<BeforeToolFn>,
    /// Callbacks fired after tool invocations.
    pub after_tool: Vec<AfterToolFn>,
    /// Reviewer of schema-valid structured final answers.
    pub review_output: Option<ReviewOutputFn>,
}

/// Runnable Wyrd Agent with local card projection and Skald loop execution.
///
/// Use `Agent::new(prompt)` for an already-resolved prompt and
/// `Agent::try_from_ref(prompt_ref, resolver)` when a durable Prompt Card must
/// be resolved before execution.
///
/// Provider, model, and system-prompt identity live on [`Prompt`]; retarget the
/// agent with [`Agent::with_prompt`] or [`Agent::try_with_prompt`].
///
/// # Example
///
/// ```no_run
/// use skald_agent::Agent;
/// use skald_prompt::{OpenAiChatOptions, openai_chat};
///
/// # async fn run_example() -> Result<(), Box<dyn std::error::Error>> {
/// let prompt = openai_chat(
///     "gpt-4o-mini",
///     OpenAiChatOptions {
///         messages: vec!["be helpful".to_owned()],
///         ..Default::default()
///     },
/// )?;
///
/// let agent = Agent::new(prompt)
///     .name("planner")
///     .version("0.3.0");
///
/// let _run = agent.run("draft the doc").await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Agent {
    /// Local Card metadata used for envelope projection.
    pub(crate) meta: CardMetadata,
    /// Preserved durable prompt reference: set when the Agent was built from
    /// one, otherwise derived on first read as the inline native form of
    /// [`Self::authored_prompt`], so constructing an Agent never copies its
    /// Prompt.
    pub(crate) prompt_ref: OnceLock<InlineableRef<PromptSpec>>,
    /// Prompt the Agent was constructed with or explicitly retargeted to.
    ///
    /// An unset [`Self::prompt_ref`] derives from this shared handle rather
    /// than the public [`Self::prompt`] field, so assigning that field never
    /// changes the exported reference, whatever order reads happen in.
    authored_prompt: Arc<Prompt>,
    /// Runtime-local tool names preserved for YAML round trips.
    pub(crate) tool_names: Vec<String>,
    /// Selected tool catalogs, preserved for Card round trips; the server
    /// binds them when it hosts the Agent, and a local run binds none.
    pub(crate) tool_sources: Vec<ToolSource>,
    /// Stable id used for tracing and diagnostics.
    pub id: String,
    /// Resolved native prompt.
    pub prompt: Arc<Prompt>,
    /// Loop execution settings.
    pub run_config: RunConfig,
    /// Run configuration exactly as the loaded Agent Card authored it, with
    /// omitted fields still omitted; `None` for an Agent built in code.
    ///
    /// [`Self::to_spec`] exports each field from here while
    /// [`Self::run_config`] still holds the value this resolved to, so an
    /// untouched loaded Agent keeps its authored spec and hash.
    pub(crate) authored_run_config: Option<AgentRunConfigSpec>,
    /// Verification bindings the loaded Agent Card declared, exported
    /// unchanged and never resolved or run by the Agent.
    pub(crate) verified_by: Vec<VerificationBinding>,
    /// Per-agent runtime-local tool cache.
    pub(crate) tools: Vec<Arc<dyn AgentTool>>,
    /// Session memory backend for this agent.
    pub(crate) session: Arc<dyn SessionMemory>,
    /// Run journal backend for this agent.
    pub(crate) journal: Arc<dyn Journal>,
    /// Runtime callback chains.
    pub(crate) callbacks: AgentCallbacks,
    /// Per-agent provider registry override. When set, overrides the global
    /// default registry for this agent's runs only. Not serialized.
    pub(crate) provider_override: Option<Arc<skald_runtime::ProviderRegistry>>,
    /// Declared execution route, projected into and read from the Card spec.
    ///
    /// A `wyrd_gateway` route sends every model call of every run through
    /// [`Self::gateway_caller`]; it never falls back to native providers.
    pub(crate) execution_route: ExecutionRoute,
    /// Host-supplied gateway seam a `wyrd_gateway` route dispatches through.
    /// Runtime state only, never serialized.
    pub(crate) gateway_caller: Option<Arc<dyn WyrdGatewayCaller>>,
    /// Response-schema preparation reused across this Agent's runs, or
    /// across a host's calls when it lends one with
    /// [`Self::with_prepared_schemas`]. Runtime state only, never serialized.
    pub(crate) schemas: Arc<PreparedSchemas>,
}

impl fmt::Debug for Agent {
    /// Formats the Agent's identity, Prompt model, run config, tool names,
    /// and execution route, omitting the Prompt body, callbacks, session, and
    /// gateway caller.
    ///
    /// # Errors
    /// Returns the formatter's error.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Agent")
            .field("id", &self.id)
            .field("name", &self.meta.name)
            .field("version", &self.meta.version)
            .field("prompt_model", &self.prompt.native().model)
            .field("run_config", &self.run_config)
            .field("tool_names", &self.tool_names)
            .field("execution_route", &self.execution_route)
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// Build an Agent from an already-resolved Prompt.
    ///
    /// Use this infallible constructor when the prompt is inline and ready to
    /// run.
    #[must_use]
    pub fn new(prompt: Prompt) -> Self {
        Self::from_resolved_parts(generate_agent_id(), OnceLock::new(), prompt)
    }

    /// Build an Agent from an already-shared resolved Prompt.
    ///
    /// Use this when a caller already owns the stable runtime id and shared
    /// prompt handle.
    #[must_use]
    pub fn from_resolved(id: impl Into<String>, prompt: Arc<Prompt>) -> Self {
        Self::from_resolved_arc_parts(id.into(), OnceLock::new(), prompt)
    }

    /// Build an Agent from a prompt reference and resolver.
    ///
    /// Use this fallible constructor when the prompt may be a durable Prompt
    /// Card reference.
    ///
    /// # Errors
    /// Returns resolver errors for card-backed prompt references.
    pub fn try_from_ref(
        prompt_ref: InlineableRef<PromptSpec>,
        resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        let prompt = resolve_prompt_ref(&prompt_ref, resolver)?;
        Ok(Self::from_resolved_parts(
            generate_agent_id(),
            OnceLock::from(prompt_ref),
            prompt,
        ))
    }

    /// Return a copy with a stable runtime id.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Return a copy retargeted to a resolved Prompt.
    #[must_use]
    pub fn with_prompt(mut self, prompt: impl Into<Arc<Prompt>>) -> Self {
        self.prompt_ref = OnceLock::new();
        self.prompt = prompt.into();
        self.authored_prompt = Arc::clone(&self.prompt);
        self
    }

    /// Return a copy retargeted through a prompt reference and resolver.
    ///
    /// # Errors
    /// Returns resolver errors for card-backed prompt references.
    pub fn try_with_prompt(
        mut self,
        prompt_ref: InlineableRef<PromptSpec>,
        resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        self.prompt = Arc::new(resolve_prompt_ref(&prompt_ref, resolver)?);
        self.authored_prompt = Arc::clone(&self.prompt);
        self.prompt_ref = OnceLock::from(prompt_ref);
        Ok(self)
    }

    /// Return a copy with a per-agent provider registry override.
    ///
    /// When set, this registry is used instead of the process-global default
    /// for every run driven by this agent. The override is purely runtime
    /// state — it is not serialized into the `AgentCard` or `AgentSpec`.
    #[must_use]
    pub fn with_provider_registry(
        mut self,
        registry: Arc<skald_runtime::ProviderRegistry>,
    ) -> Self {
        self.provider_override = Some(registry);
        self
    }

    /// Return the effective provider registry for this agent.
    ///
    /// Returns the per-agent override when set, otherwise `fallback`.
    pub fn effective_providers<'a>(
        &'a self,
        fallback: &'a skald_runtime::ProviderRegistry,
    ) -> &'a skald_runtime::ProviderRegistry {
        self.provider_override.as_deref().unwrap_or(fallback)
    }

    /// Return a copy declaring `route` as this Agent's execution route.
    ///
    /// The route is durable identity: [`Self::to_spec`] projects it and
    /// [`Self::from_card`] restores it. Applying it to a clone is how one
    /// invocation overrides the route whole without touching the original.
    #[must_use]
    pub fn with_execution_route(mut self, route: ExecutionRoute) -> Self {
        self.execution_route = route;
        self
    }

    /// Return a copy whose `wyrd_gateway` route dispatches through `caller`.
    ///
    /// The caller is host-owned runtime state, never serialized; a `native`
    /// route ignores it.
    #[must_use]
    pub fn with_gateway_caller(mut self, caller: Arc<dyn WyrdGatewayCaller>) -> Self {
        self.gateway_caller = Some(caller);
        self
    }

    /// Reuse `schemas` to prepare each outgoing response schema, so a host
    /// running many Agents with unchanged schemas compiles each once.
    /// The answer is still validated against the exact schema each request
    /// sends.
    #[must_use]
    pub fn with_prepared_schemas(mut self, schemas: Arc<PreparedSchemas>) -> Self {
        self.schemas = schemas;
        self
    }

    /// Return the declared execution route.
    #[must_use]
    pub fn execution_route(&self) -> &ExecutionRoute {
        &self.execution_route
    }

    /// Build the gateway registry one run of `prompt` must use, or `None` for
    /// a `native` route.
    ///
    /// A `wyrd_gateway` route addresses `<deployment>/<prompt model>` through
    /// the host's gateway caller, so a run never reaches native provider
    /// credentials. This runs before any journal, session, or provider IO.
    ///
    /// # Errors
    /// Returns [`AgentError::InvalidArgument`] for `execution_route` when the
    /// route is `wyrd_gateway` but no gateway caller is configured, or the
    /// Prompt model is not a gateway model identifier.
    pub fn route_registry(
        &self,
        prompt: &Prompt,
    ) -> AgentResult<Option<skald_runtime::ProviderRegistry>> {
        let ExecutionRoute::WyrdGateway { deployment } = &self.execution_route else {
            return Ok(None);
        };
        let refuse = |detail: &str| AgentError::InvalidArgument {
            name: "execution_route".to_owned(),
            detail: format!("agent '{}' {detail}", self.id),
        };
        let caller = self.gateway_caller.as_ref().ok_or_else(|| {
            refuse("routes through the Wyrd gateway, but no gateway caller is configured")
        })?;
        wyrd_gateway_registry(Arc::clone(caller), prompt.native(), deployment)
            .map(Some)
            .ok_or_else(|| refuse("has a Prompt model that is not a gateway model identifier"))
    }

    /// Return a copy with one runtime-local tool appended.
    #[must_use]
    pub fn with_tool(mut self, tool: Arc<dyn AgentTool>) -> Self {
        self.tool_names.push(tool.name().to_owned());
        self.tools.push(tool);
        self
    }

    /// Alias for [`with_tool`](Self::with_tool).
    #[must_use]
    pub fn add_tool(self, tool: Arc<dyn AgentTool>) -> Self {
        self.with_tool(tool)
    }

    /// Return a copy with the full runtime-local tool cache replaced.
    #[must_use]
    pub fn with_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Arc<dyn AgentTool>>,
    {
        self.tools = tools.into_iter().collect();
        self.tool_names = self
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        self
    }

    /// Alias for [`with_tools`](Self::with_tools).
    #[must_use]
    pub fn set_tools(self, tools: Vec<Arc<dyn AgentTool>>) -> Self {
        self.with_tools(tools)
    }

    /// Return a copy with a new run configuration.
    #[must_use]
    pub fn with_run_config(mut self, run_config: RunConfig) -> Self {
        self.run_config = run_config;
        self
    }

    /// Return a copy with a session memory backend.
    #[must_use]
    pub fn with_session(mut self, session: Arc<dyn SessionMemory>) -> Self {
        self.session = session;
        self
    }

    /// Return a copy with a run journal backend.
    #[must_use]
    pub fn with_journal(mut self, journal: Arc<dyn Journal>) -> Self {
        self.journal = journal;
        self
    }

    /// Return a copy with a card name.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.meta.name = Some(name.into());
        self
    }

    /// Return a copy with a card version.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.meta.version = Some(version.into());
        self
    }

    /// Return a copy with labels.
    #[must_use]
    pub fn labels(mut self, labels: Labels) -> Self {
        self.meta.labels = labels;
        self
    }

    /// Return a copy with annotations.
    #[must_use]
    pub fn annotations(mut self, annotations: Annotations) -> Self {
        self.meta.annotations = annotations;
        self
    }

    /// Registers a callback fired before the agent run begins.
    #[must_use]
    pub fn before_agent(mut self, callback: BeforeAgentFn) -> Self {
        self.callbacks.before_agent.push(callback);
        self
    }

    /// Registers a callback fired after the agent run completes.
    #[must_use]
    pub fn after_agent(mut self, callback: AfterAgentFn) -> Self {
        self.callbacks.after_agent.push(callback);
        self
    }

    /// Registers a callback fired before one provider request is sent.
    #[must_use]
    pub fn before_model(mut self, callback: BeforeModelFn) -> Self {
        self.callbacks.before_model.push(callback);
        self
    }

    /// Registers a callback fired after one provider response is received.
    #[must_use]
    pub fn after_model(mut self, callback: AfterModelFn) -> Self {
        self.callbacks.after_model.push(callback);
        self
    }

    /// Registers a callback fired before one tool invocation.
    #[must_use]
    pub fn before_tool(mut self, callback: BeforeToolFn) -> Self {
        self.callbacks.before_tool.push(callback);
        self
    }

    /// Registers a callback fired after one tool invocation.
    #[must_use]
    pub fn after_tool(mut self, callback: AfterToolFn) -> Self {
        self.callbacks.after_tool.push(callback);
        self
    }

    /// Reviews each schema-valid structured final answer with `callback`,
    /// replacing any earlier reviewer.
    #[must_use]
    pub fn review_output(mut self, callback: ReviewOutputFn) -> Self {
        self.callbacks.review_output = Some(callback);
        self
    }

    /// Borrow the runtime id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Borrow the resolved prompt.
    #[must_use]
    pub fn prompt(&self) -> &Arc<Prompt> {
        &self.prompt
    }

    /// Borrow the run configuration.
    #[must_use]
    pub fn run_config(&self) -> &RunConfig {
        &self.run_config
    }

    /// Borrow resolved runtime-local tools.
    #[must_use]
    pub fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }

    /// Borrow local Card metadata.
    #[must_use]
    pub fn meta(&self) -> &CardMetadata {
        &self.meta
    }

    /// Return the optional card name.
    #[must_use]
    pub fn name_str(&self) -> Option<&str> {
        self.meta.name.as_deref()
    }

    /// Return the optional card version.
    #[must_use]
    pub fn version_str(&self) -> Option<&str> {
        self.meta.version.as_deref()
    }

    /// Return the preserved prompt reference, or for an Agent built from a
    /// resolved Prompt, the inline native form of the Prompt it was built
    /// with or retargeted to through [`Self::with_prompt`].
    ///
    /// Reassigning the public [`Self::prompt`] field changes what runs, not
    /// what this exports.
    #[must_use]
    pub fn prompt_ref(&self) -> &InlineableRef<PromptSpec> {
        self.prompt_ref.get_or_init(|| {
            InlineableRef::from(self.authored_prompt.as_ref().clone().into_native())
        })
    }

    /// Return preserved runtime-local tool names.
    #[must_use]
    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    /// Return this agent's card reference when name and version are set.
    ///
    /// # Errors
    /// Returns validation errors when identity fields are malformed.
    pub fn card_ref(&self) -> Result<Option<CardRef>, WyrdError> {
        if self.meta.name.is_none() || self.meta.version.is_none() {
            return Ok(None);
        }
        let Some(card) = self.identity_card() else {
            return Ok(None);
        };
        card.card_ref().map(Some)
    }

    /// Save this Agent Card YAML envelope to local disk.
    ///
    /// # Errors
    /// Returns identity, IO, YAML, or validation errors.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), WyrdError> {
        let path = path.as_ref();
        let yaml = self.to_yaml_string()?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| AgentCardError::io(parent.display().to_string(), &error))?;
        }
        std::fs::write(path, yaml)
            .map_err(|error| AgentCardError::io(path.display().to_string(), &error))?;
        Ok(())
    }

    /// Load an Agent Card from YAML using explicit tool and prompt resolvers.
    ///
    /// # Errors
    /// Returns card load, prompt resolution, or tool resolution errors.
    pub fn from_yaml_path(
        path: impl AsRef<Path>,
        tool_resolver: &dyn ToolResolver,
        prompt_resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        let path = path.as_ref();
        let yaml = std::fs::read_to_string(path)
            .map_err(|error| AgentCardError::io(path.display().to_string(), &error))?;
        Self::from_yaml_str(&yaml, tool_resolver, prompt_resolver)
    }

    /// Load an Agent Card from a YAML string using explicit resolvers.
    ///
    /// # Errors
    /// Returns YAML, prompt resolution, or tool resolution errors.
    pub fn from_yaml_str(
        input: &str,
        tool_resolver: &dyn ToolResolver,
        prompt_resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        let card: AgentCard =
            serde_yaml::from_str(input).map_err(|error| AgentCardError::yaml(&error))?;
        Self::from_card(card, tool_resolver, prompt_resolver)
    }

    /// Convert this Agent Card to a YAML string.
    ///
    /// # Errors
    /// Returns identity, validation, or YAML errors.
    pub fn to_yaml_string(&self) -> Result<String, WyrdError> {
        serde_yaml::to_string(&self.to_card()?).map_err(|error| AgentCardError::yaml(&error).into())
    }

    /// Convert this agent into a typed Agent Card envelope.
    ///
    /// # Errors
    /// Returns missing identity or invalid identity errors.
    pub fn to_card(&self) -> Result<AgentCard, WyrdError> {
        let mut card = self.identity_card().ok_or(AgentCardError::MissingName)?;
        if self.meta.version.is_none() {
            return Err(AgentCardError::MissingVersion.into());
        }
        card.spec = self.to_spec();
        card.spec.validate()?;
        card.cascade_children = derive_cascade_children(&card.spec);
        Ok(card)
    }

    /// Alias for projecting this agent into wire envelope form.
    ///
    /// # Errors
    /// Returns missing identity or invalid identity errors.
    pub fn to_wire(&self) -> Result<AgentWire, WyrdError> {
        self.to_card()
    }

    /// Reconstruct an agent from a typed Agent Card envelope.
    ///
    /// The Card's run configuration resolves to runtime defaults for
    /// execution, while the authored form and verification bindings are kept
    /// so [`Self::to_spec`] exports the Card's spec unchanged.
    ///
    /// # Errors
    /// Returns prompt resolution or tool resolution errors.
    pub fn from_card(
        card: AgentCard,
        tool_resolver: &dyn ToolResolver,
        prompt_resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        card.spec.validate()?;
        let mut tools = Vec::with_capacity(card.spec.tool_names.len());
        for name in &card.spec.tool_names {
            tools.push(tool_resolver.resolve(name).map_err(tool_resolution_error)?);
        }

        let mut agent = Self::try_from_ref(card.spec.prompt.clone(), prompt_resolver)?
            .with_id(card.name.clone())
            .with_execution_route(card.spec.execution_route.clone())
            .with_run_config(run_config_from_agent_run_config_spec(&card.spec.run_config))
            .with_tools(tools);
        agent.meta = CardMetadata {
            name: Some(card.name),
            version: Some(card.version),
            uid: (!card.uid.is_empty()).then_some(card.uid),
            labels: card.labels,
            annotations: card.annotations,
        };
        agent.tool_names = card.spec.tool_names;
        agent.tool_sources = card.spec.tool_sources;
        agent.authored_run_config = Some(card.spec.run_config);
        agent.verified_by = card.spec.verified_by;
        Ok(agent)
    }

    /// Alias for reconstructing this agent from wire envelope form.
    ///
    /// # Errors
    /// Returns prompt resolution or tool resolution errors.
    pub fn from_wire(
        wire: AgentWire,
        tool_resolver: &dyn ToolResolver,
        prompt_resolver: &dyn PromptResolver,
    ) -> Result<Self, WyrdError> {
        Self::from_card(wire, tool_resolver, prompt_resolver)
    }

    /// Validate whether this local Agent Card can be durably registered.
    ///
    /// # Errors
    /// Returns `WYRD_AGENT_422_RUNTIME_LOCAL_TOOLS_NOT_REGISTRABLE` when
    /// runtime-local tool names are present.
    pub fn validate_registrable(&self) -> Result<(), WyrdError> {
        if self.tool_names.is_empty() {
            Ok(())
        } else {
            Err(AgentCardError::RuntimeLocalToolsNotRegistrable {
                tool_names: self.tool_names.clone(),
            }
            .into())
        }
    }

    /// Derive cascade children from this agent's durable spec.
    #[must_use]
    pub fn cascade_children(&self) -> Vec<CardRef> {
        derive_cascade_children(&self.to_spec())
    }

    /// Run the bounded tool loop using the stored or default provider registry.
    ///
    /// Equivalent to [`Self::run_with`] with the process default registry and
    /// no session.
    ///
    /// # Errors
    /// Returns the errors of [`Self::run_with`].
    pub async fn run(&self, input: &str) -> AgentResult<AgentRun> {
        let providers = skald_runtime::default_registry();
        self.run_with(providers.as_ref(), None, input).await
    }

    /// Builds an Agent with identity `id` that owns `prompt`; see
    /// [`Self::from_resolved_arc_parts`] for the reference and default-field
    /// contract.
    fn from_resolved_parts(
        id: String,
        prompt_ref: OnceLock<InlineableRef<PromptSpec>>,
        prompt: Prompt,
    ) -> Self {
        Self::from_resolved_arc_parts(id, prompt_ref, Arc::new(prompt))
    }

    /// Builds an Agent with identity `id` over an already resolved shared
    /// Prompt and its authored reference (empty to derive it from the Prompt
    /// on first read); every other field takes its default,
    /// including the native execution route and no gateway caller.
    fn from_resolved_arc_parts(
        id: String,
        prompt_ref: OnceLock<InlineableRef<PromptSpec>>,
        prompt: Arc<Prompt>,
    ) -> Self {
        Self {
            meta: CardMetadata::default(),
            prompt_ref,
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            id,
            authored_prompt: Arc::clone(&prompt),
            prompt,
            run_config: RunConfig::default(),
            authored_run_config: None,
            verified_by: Vec::new(),
            tools: Vec::new(),
            session: Arc::new(NoSession),
            journal: Arc::new(NoopJournal),
            callbacks: AgentCallbacks::default(),
            provider_override: None,
            execution_route: ExecutionRoute::Native {},
            gateway_caller: None,
            schemas: Arc::default(),
        }
    }

    /// Project this agent into its pure durable [`AgentSpec`] body.
    ///
    /// A loaded Agent exports its Card's verification bindings and, through
    /// [`Self::run_config_spec`], its authored run configuration; an Agent
    /// built in code exports its current configuration and no bindings.
    #[must_use]
    pub fn to_spec(&self) -> AgentSpec {
        AgentSpec {
            prompt: self.prompt_ref().clone(),
            execution_route: self.execution_route.clone(),
            tool_names: self.tool_names.clone(),
            tool_sources: self.tool_sources.clone(),
            run_config: self.run_config_spec(),
            verified_by: self.verified_by.clone(),
        }
    }

    /// Projects [`Self::run_config`] into its durable spec form.
    ///
    /// For a loaded Agent, a field whose current value still equals what the
    /// authored field resolved to exports as authored, so an omitted default
    /// stays omitted and an explicit one stays explicit. A field changed
    /// since load, through [`Self::with_run_config`] or the public field,
    /// exports its current value. Comparing per field keeps unrelated
    /// authored values when only one setting is edited.
    fn run_config_spec(&self) -> AgentRunConfigSpec {
        /// Keeps the authored value unless the current one moved off what
        /// that authored value resolved to.
        fn keep<T: PartialEq>(
            authored: Option<T>,
            loaded: Option<T>,
            current: Option<T>,
        ) -> Option<T> {
            if current == loaded { authored } else { current }
        }
        let current = agent_run_config_spec_from_run_config(&self.run_config);
        let Some(authored) = &self.authored_run_config else {
            return current;
        };
        let loaded =
            agent_run_config_spec_from_run_config(&run_config_from_agent_run_config_spec(authored));
        AgentRunConfigSpec {
            max_iterations: keep(
                authored.max_iterations,
                loaded.max_iterations,
                current.max_iterations,
            ),
            tool_concurrency_cap: keep(
                authored.tool_concurrency_cap,
                loaded.tool_concurrency_cap,
                current.tool_concurrency_cap,
            ),
            session_recent_limit: keep(
                authored.session_recent_limit,
                loaded.session_recent_limit,
                current.session_recent_limit,
            ),
            timeout_ms: keep(authored.timeout_ms, loaded.timeout_ms, current.timeout_ms),
            max_context_tokens: keep(
                authored.max_context_tokens,
                loaded.max_context_tokens,
                current.max_context_tokens,
            ),
            context_overflow: keep(
                authored.context_overflow,
                loaded.context_overflow,
                current.context_overflow,
            ),
            compact_at_percent: keep(
                authored.compact_at_percent,
                loaded.compact_at_percent,
                current.compact_at_percent,
            ),
        }
    }

    fn identity_card(&self) -> Option<AgentCard> {
        let name = self.meta.name.clone()?;
        let Some(version) = self.meta.version.clone() else {
            return Some(AgentCard {
                name,
                version: String::new(),
                uid: self.meta.uid.clone().unwrap_or_default(),
                labels: self.meta.labels.clone(),
                annotations: self.meta.annotations.clone(),
                spec: self.to_spec(),
                cascade_children: self.cascade_children(),
                created_at: chrono::Utc::now(),
            });
        };
        Some(AgentCard {
            name,
            version,
            uid: self.meta.uid.clone().unwrap_or_default(),
            labels: self.meta.labels.clone(),
            annotations: self.meta.annotations.clone(),
            spec: self.to_spec(),
            cascade_children: self.cascade_children(),
            created_at: chrono::Utc::now(),
        })
    }
}

/// Convert Skald `RunConfig` into the pure Agent Card spec mirror.
#[must_use]
pub fn agent_run_config_spec_from_run_config(run_config: &RunConfig) -> AgentRunConfigSpec {
    AgentRunConfigSpec {
        max_iterations: Some(run_config.max_iterations),
        tool_concurrency_cap: run_config.tool_concurrency_cap,
        session_recent_limit: run_config.session_recent_limit,
        timeout_ms: run_config.timeout.map(duration_to_millis),
        max_context_tokens: Some(run_config.max_context_tokens),
        context_overflow: Some(run_config.context_overflow),
        compact_at_percent: Some(run_config.compact_at_percent),
    }
}

/// Convert the pure Agent Card run config mirror into Skald `RunConfig`.
#[must_use]
pub fn run_config_from_agent_run_config_spec(spec: &AgentRunConfigSpec) -> RunConfig {
    let mut run_config = RunConfig::default();
    if let Some(max_iterations) = spec.max_iterations {
        run_config.max_iterations = max_iterations;
    }
    if let Some(tool_concurrency_cap) = spec.tool_concurrency_cap {
        run_config.tool_concurrency_cap = Some(tool_concurrency_cap);
    }
    if let Some(session_recent_limit) = spec.session_recent_limit {
        run_config.session_recent_limit = Some(session_recent_limit);
    }
    if let Some(timeout_ms) = spec.timeout_ms {
        run_config.timeout = Some(Duration::from_millis(timeout_ms));
    }
    if let Some(max_context_tokens) = spec.max_context_tokens {
        run_config.max_context_tokens = max_context_tokens;
    }
    if let Some(context_overflow) = spec.context_overflow {
        run_config.context_overflow = context_overflow;
    }
    if let Some(compact_at_percent) = spec.compact_at_percent {
        run_config.compact_at_percent = compact_at_percent;
    }
    run_config
}

/// Derive `CardRef` cascade children from an Agent spec.
#[must_use]
pub fn derive_cascade_children(spec: &AgentSpec) -> Vec<CardRef> {
    exact_prompt_ref(&spec.prompt).into_iter().collect()
}

/// The exact Prompt reference a durable or versioned sibling slot names.
fn exact_prompt_ref(prompt_ref: &InlineableRef<PromptSpec>) -> Option<CardRef> {
    match prompt_ref {
        InlineableRef::Ref(card_ref) => Some(card_ref.clone()),
        InlineableRef::Sibling { sibling } => sibling.to_card_ref(),
        InlineableRef::Inline(_) | InlineableRef::Path(_) => None,
    }
}

fn resolve_prompt_ref(
    prompt_ref: &InlineableRef<PromptSpec>,
    resolver: &dyn PromptResolver,
) -> Result<Prompt, WyrdError> {
    match prompt_ref {
        InlineableRef::Inline(prompt) => Ok(Prompt::from_native((**prompt).clone())),
        InlineableRef::Ref(_) | InlineableRef::Sibling { .. } => resolver.resolve(prompt_ref),
        InlineableRef::Path(_) => Err(unresolved_prompt_path_error()),
    }
}

/// Return the stable error for an unresolved loader-only prompt path.
fn unresolved_prompt_path_error() -> WyrdError {
    WyrdError::RegistryUnresolvedPathRef {
        message: "prompt path must be rewritten by the loader before runtime resolution".to_owned(),
        details: serde_json::json!({"field": "prompt"}),
    }
}

fn prompt_registry() -> &'static RwLock<HashMap<String, Arc<Prompt>>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, Arc<Prompt>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

fn prompt_key(card_ref: &CardRef) -> String {
    card_ref.to_string()
}

fn tool_resolution_error(error: ToolError) -> AgentCardError {
    match error {
        ToolError::NotRegistered { name, available } => {
            AgentCardError::RuntimeLocalToolNotFound { name, available }
        }
        other => AgentCardError::RuntimeLocalToolNotFound {
            name: "unknown".to_owned(),
            available: vec![other.to_string()],
        },
    }
}

fn duration_to_millis(duration: Duration) -> u64 {
    let millis = duration.as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn generate_agent_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

#[cfg(test)]
mod tests {
    use skald_tool::ToolRegistry;
    use wyrd_spec::ContextOverflow;

    use super::{Agent, default_prompt_resolver};

    const BASE_AGENT_YAML: &str = r#"
apiVersion: wyrd/v1
kind: Agent
metadata:
  name: context-budget-agent
  version: 1.0.0
spec:
  prompt:
    provider: openai
    model: gpt-4o-mini
    messages:
      - role: user
        content: "hello"
  execution_route:
    kind: native
"#;

    /// Loading an Agent YAML without context fields resolves runtime defaults
    /// (`300_000` / `compact` / `90`) while keeping those fields omitted on
    /// YAML round-trip; overriding one field exports only that override, and
    /// invalid YAML values are rejected.
    ///
    /// # Panics
    /// Panics if defaults, round-trip preservation, or invalid rejection fails.
    #[test]
    fn yaml_round_trip_preserves_omitted_context_defaults_and_rejects_invalid() {
        let tools = ToolRegistry::new();
        let agent = Agent::from_yaml_str(BASE_AGENT_YAML, &tools, default_prompt_resolver())
            .expect("default YAML loads");

        assert_eq!(agent.run_config.max_context_tokens, 300_000);
        assert_eq!(agent.run_config.context_overflow, ContextOverflow::Compact);
        assert_eq!(agent.run_config.compact_at_percent, 90);

        let exported_spec = agent.to_spec();
        assert_eq!(exported_spec.run_config.max_context_tokens, None);
        assert_eq!(exported_spec.run_config.context_overflow, None);
        assert_eq!(exported_spec.run_config.compact_at_percent, None);

        let exported_yaml = agent.to_yaml_string().expect("round-trip yaml");
        assert!(!exported_yaml.contains("max_context_tokens"));
        assert!(!exported_yaml.contains("context_overflow"));
        assert!(!exported_yaml.contains("compact_at_percent"));

        let mut edited = agent.clone();
        edited.run_config.context_overflow = ContextOverflow::Stop;
        let edited_spec = edited.to_spec();
        assert_eq!(edited_spec.run_config.max_context_tokens, None);
        assert_eq!(
            edited_spec.run_config.context_overflow,
            Some(ContextOverflow::Stop)
        );
        assert_eq!(edited_spec.run_config.compact_at_percent, None);

        let overridden_yaml = format!(
            "{BASE_AGENT_YAML}  run_config:\n    max_context_tokens: 64000\n    context_overflow: stop\n    compact_at_percent: 80\n"
        );
        let overridden = Agent::from_yaml_str(&overridden_yaml, &tools, default_prompt_resolver())
            .expect("overridden YAML loads");
        assert_eq!(overridden.run_config.max_context_tokens, 64_000);
        assert_eq!(
            overridden.run_config.context_overflow,
            ContextOverflow::Stop
        );
        assert_eq!(overridden.run_config.compact_at_percent, 80);

        let invalid_yaml =
            format!("{BASE_AGENT_YAML}  run_config:\n    max_context_tokens: 0\n");
        assert!(
            Agent::from_yaml_str(&invalid_yaml, &tools, default_prompt_resolver()).is_err(),
            "zero max_context_tokens must be rejected on YAML load"
        );
    }
}
