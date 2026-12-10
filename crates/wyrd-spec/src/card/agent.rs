//! Agent Card durable contract.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::api_version::ApiVersion;
use crate::card::verifier::VerificationBinding;
use crate::envelope::{Card, CardKind, Metadata as EnvelopeMetadata, Relationships, Spec};
use crate::error::WyrdError;
use crate::ids::{CardName, CardUid, ProviderDeploymentName};
use crate::metadata::{Annotations, Labels};
use crate::reference::{CardRef, InlineableRef};
use wyrd_semver::VersionBlock;

/// Policy applied when an Agent's active context approaches or exceeds its
/// configured token budget.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContextOverflow {
    /// Compact the active context and continue within the configured budget.
    #[default]
    Compact,
    /// Stop and fail explicitly without summarizing or truncating history.
    Stop,
}

/// Default maximum active context budget in tokens for an Agent run.
pub const DEFAULT_MAX_CONTEXT_TOKENS: u64 = 300_000;

/// Default policy when an Agent's active context approaches its token budget.
pub const DEFAULT_CONTEXT_OVERFLOW: ContextOverflow = ContextOverflow::Compact;

/// Default percentage of `max_context_tokens` at which compaction triggers.
pub const DEFAULT_COMPACT_AT_PERCENT: u8 = 90;

/// Pure-serde mirror of the Skald agent run configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct AgentRunConfigSpec {
    /// Maximum loop iterations before the agent stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
    /// Maximum concurrent runtime-local tool calls per model iteration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_concurrency_cap: Option<usize>,
    /// Maximum recent session turns loaded at run start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_recent_limit: Option<usize>,
    /// Overall agent run timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Maximum active context budget in tokens before overflow policy applies.
    ///
    /// Defaults to [`DEFAULT_MAX_CONTEXT_TOKENS`] (`300_000`) when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<u64>,
    /// Policy when active context approaches or exceeds `max_context_tokens`.
    ///
    /// Defaults to [`DEFAULT_CONTEXT_OVERFLOW`] (`compact`) when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_overflow: Option<ContextOverflow>,
    /// Percentage of `max_context_tokens` (`1..=100`) at which compaction triggers.
    ///
    /// Defaults to [`DEFAULT_COMPACT_AT_PERCENT`] (`90`) when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_at_percent: Option<u8>,
}

impl AgentRunConfigSpec {
    /// Validate the authored context-budget settings.
    ///
    /// Rejects `max_context_tokens == Some(0)` and `compact_at_percent` outside
    /// `1..=100`.
    ///
    /// # Errors
    /// Returns [`WyrdError::AgentValidation`] when any configured field is
    /// invalid.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if self.max_context_tokens == Some(0) {
            return Err(validation_error(
                "run_config.max_context_tokens must be greater than 0",
            ));
        }
        if let Some(percent) = self.compact_at_percent
            && !(1..=100).contains(&percent)
        {
            return Err(validation_error(format!(
                "run_config.compact_at_percent must be between 1 and 100, got {percent}"
            )));
        }
        Ok(())
    }
}

/// Where an Agent's model calls go.
///
/// Required on every Agent and replaceable whole for one invocation; it is
/// never inferred from the Prompt provider or model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionRoute {
    /// The executing host's provider configuration named by the Prompt
    /// provider; refused in server-controlled execution. An empty struct
    /// variant so `deny_unknown_fields` refuses a stray `deployment`.
    Native {},
    /// The tenant's Wyrd gateway, addressing `<deployment>/<prompt model>`.
    WyrdGateway {
        /// Named gateway deployment, not an adapter or model address.
        #[cfg_attr(feature = "server", schema(value_type = String))]
        deployment: ProviderDeploymentName,
    },
}

/// One server-owned built-in Agent tool.
///
/// The closed catalog a Verifier step Agent may name in
/// [`AgentSpec::tool_names`] and the exact object a `tool:invoke` permission
/// may be scoped to. Registration and authorization share this one
/// vocabulary, so a name is either a built-in everywhere or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub enum BuiltinTool {
    /// List Cards the caller may read.
    #[serde(rename = "cards.list")]
    CardsList,
    /// Read one Card by exact reference or kind-qualified UID.
    #[serde(rename = "cards.get")]
    CardsGet,
    /// List Bifrost tables the caller may read.
    #[serde(rename = "bifrost.list_tables")]
    BifrostListTables,
    /// Describe one Bifrost table.
    #[serde(rename = "bifrost.describe_table")]
    BifrostDescribeTable,
    /// Run one read-only Bifrost query.
    #[serde(rename = "bifrost.query")]
    BifrostQuery,
    /// List workspace files.
    #[serde(rename = "fs.list")]
    FsList,
    /// Read bounded UTF-8 workspace text with line locators.
    #[serde(rename = "fs.read")]
    FsRead,
    /// Search workspace text files for matching lines.
    #[serde(rename = "fs.search")]
    FsSearch,
    /// Extract one workspace document into JSON under `/work`.
    #[serde(rename = "fs.extract")]
    FsExtract,
    /// Create or replace one UTF-8 file in the invocation's private `/work`.
    #[serde(rename = "fs.write")]
    FsWrite,
    /// Run sandboxed Python over the workspace.
    #[serde(rename = "code.run")]
    CodeRun,
    /// Retain a `/work` file, directory, or JSON value under a logical name
    /// for the step's successors; only a step Agent may declare it.
    #[serde(rename = "publish")]
    Publish,
    /// List one page of an exact Artifact's stored files without reading a
    /// byte.
    #[serde(rename = "artifacts.list_files")]
    ArtifactsListFiles,
    /// Copy one verified Artifact original into the invocation's `/work`.
    #[serde(rename = "artifacts.download")]
    ArtifactsDownload,
    /// Read a bounded image or table selection of an Artifact file or a
    /// workspace file, with its identity and digest.
    #[serde(rename = "artifacts.open")]
    ArtifactsOpen,
    /// Find Experiment Runs by status, labels, parameters, metrics, Cards,
    /// and source.
    #[serde(rename = "experiments.search_runs")]
    ExperimentsSearchRuns,
    /// Page the exact Artifact Cards a Run recorded as outputs.
    #[serde(rename = "experiments.list_artifacts")]
    ExperimentsListArtifacts,
}

/// One tool of a registered external MCP server.
///
/// The exact `Mcp` Card version, by its tenant-local UID, and the upstream
/// tool name as that server spells it. A new version of the Card is a new
/// UID, so this identity never follows a re-registration.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExternalTool {
    /// UID of the exact registered `Mcp` Card.
    pub mcp_card_uid: CardUid,
    /// Upstream tool name, unchanged.
    pub tool: String,
}

/// The identity of one Agent tool: a built-in or an external MCP tool.
///
/// The object a `tool:invoke` permission is scoped to and the tool a
/// tool-call record names. A built-in is its wire name, as before; an
/// external tool is an object, so the two never share a spelling.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum ToolId {
    /// A server-owned built-in.
    Builtin(BuiltinTool),
    /// A tool of a registered external MCP server.
    External(ExternalTool),
}

impl From<BuiltinTool> for ToolId {
    /// The identity of built-in `tool`: its wire name, unchanged. Never an
    /// external identity, whatever the name.
    fn from(tool: BuiltinTool) -> Self {
        Self::Builtin(tool)
    }
}

impl From<ExternalTool> for ToolId {
    /// The identity of external `tool`: its exact `Mcp` Card UID and
    /// upstream name, both unchanged, so it never equals a built-in.
    fn from(tool: ExternalTool) -> Self {
        Self::External(tool)
    }
}

impl PartialEq<BuiltinTool> for ToolId {
    /// Whether this identity is exactly the built-in `other`. An external
    /// tool equals no built-in, even one whose upstream name is spelled the
    /// same.
    fn eq(&self, other: &BuiltinTool) -> bool {
        matches!(self, Self::Builtin(tool) if tool == other)
    }
}

impl std::fmt::Display for ToolId {
    /// The built-in's wire name, or `<mcp card uid>/<upstream tool>`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin(tool) => formatter.write_str(tool.as_str()),
            Self::External(tool) => write!(formatter, "{}/{}", tool.mcp_card_uid, tool.tool),
        }
    }
}

impl BuiltinTool {
    /// Every built-in, in catalog order.
    pub const ALL: [Self; 17] = [
        Self::CardsList,
        Self::CardsGet,
        Self::BifrostListTables,
        Self::BifrostDescribeTable,
        Self::BifrostQuery,
        Self::FsList,
        Self::FsRead,
        Self::FsSearch,
        Self::FsExtract,
        Self::FsWrite,
        Self::CodeRun,
        Self::Publish,
        Self::ArtifactsListFiles,
        Self::ArtifactsDownload,
        Self::ArtifactsOpen,
        Self::ExperimentsSearchRuns,
        Self::ExperimentsListArtifacts,
    ];

    /// The wire name, identical to the serde spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CardsList => "cards.list",
            Self::CardsGet => "cards.get",
            Self::BifrostListTables => "bifrost.list_tables",
            Self::BifrostDescribeTable => "bifrost.describe_table",
            Self::BifrostQuery => "bifrost.query",
            Self::FsList => "fs.list",
            Self::FsRead => "fs.read",
            Self::FsSearch => "fs.search",
            Self::FsExtract => "fs.extract",
            Self::FsWrite => "fs.write",
            Self::CodeRun => "code.run",
            Self::Publish => "publish",
            Self::ArtifactsListFiles => "artifacts.list_files",
            Self::ArtifactsDownload => "artifacts.download",
            Self::ArtifactsOpen => "artifacts.open",
            Self::ExperimentsSearchRuns => "experiments.search_runs",
            Self::ExperimentsListArtifacts => "experiments.list_artifacts",
        }
    }

    /// The built-in with this exact wire name; prefixes, paths, and case
    /// variants name no built-in.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.as_str() == name)
    }

    /// True for the `fs.*` tools that read a declared workspace; `fs.write`
    /// writes private scratch and needs none.
    #[must_use]
    pub const fn is_filesystem(self) -> bool {
        matches!(
            self,
            Self::FsList | Self::FsRead | Self::FsSearch | Self::FsExtract
        )
    }

    /// True for every tool that runs in the invocation's workspace: the
    /// filesystem tools, `fs.write`, `code.run`, `publish`,
    /// `artifacts.download`, and `artifacts.open`. Without a declared
    /// workspace they share a private scratch-only one.
    #[must_use]
    pub const fn uses_workspace(self) -> bool {
        self.is_filesystem()
            || matches!(
                self,
                Self::FsWrite
                    | Self::CodeRun
                    | Self::Publish
                    | Self::ArtifactsDownload
                    | Self::ArtifactsOpen
            )
    }

    /// True for the tools that create files in private `/work` scratch,
    /// `fs.write`, `code.run`, and `artifacts.download`. Selecting one gives
    /// the filesystem reading tools something to read, so they need no
    /// declared input workspace.
    pub const fn writes_scratch(self) -> bool {
        matches!(
            self,
            Self::FsWrite | Self::CodeRun | Self::ArtifactsDownload
        )
    }
}

/// Agent authoring body inside a Wyrd Agent Card envelope.
///
/// `F` is the inline Prompt's form: [`Compiled`] to execute, or
/// [`Authored`] for a descriptive read of retained evidence that never
/// compiles. Both forms share one wire form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "server", schema(bound = ""))]
#[serde(deny_unknown_fields, bound = "")]
#[schemars(rename = "AgentSpec", bound = "F: PromptForm")]
pub struct AgentSpec<F: PromptForm = Compiled> {
    /// Prompt reference preserved on disk and resolved by `skald-agent`.
    #[cfg_attr(feature = "server", schema(value_type = serde_json::Value))]
    #[serde(deserialize_with = "inline_prompt::<_, F>")]
    pub prompt: InlineableRef<F::Prompt>,
    /// Declared execution route; invocations may replace it whole.
    pub execution_route: ExecutionRoute,
    /// Runtime-local tool names resolved from a local Skald tool registry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_names: Vec<String>,
    /// Whole tool catalogs selected beside `tool_names`; the two form one
    /// deduplicated selection, and selecting a catalog grants no permission.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_sources: Vec<ToolSource>,
    /// Agent run configuration.
    #[serde(default, skip_serializing_if = "is_default_run_config")]
    pub run_config: AgentRunConfigSpec,
    /// Continuous verification bindings owned by this standalone Agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_by: Vec<VerificationBinding>,
}

impl<F: PromptForm> AgentSpec<F> {
    /// Validate this Agent spec's durable configuration.
    ///
    /// # Errors
    /// Returns [`WyrdError::AgentValidation`] when `run_config` contains
    /// invalid context-budget settings.
    pub fn validate(&self) -> Result<(), WyrdError> {
        self.run_config.validate()
    }

    /// Whether this Agent declares the built-in `publish` tool, whose
    /// publications only queued execution keeps. Pure: no IO.
    #[must_use]
    pub fn publishes(&self) -> bool {
        let publish = |name: &String| name == BuiltinTool::Publish.as_str();
        self.tool_names.iter().any(publish)
            || self.tool_sources.iter().any(|source| {
                matches!(source, ToolSource::Wyrd { only: Some(only) } if only.iter().any(publish))
            })
    }

    /// The built-in tools this Agent selects: its `tool_names`, then what
    /// each `wyrd` source adds, each tool once in selection order.
    ///
    /// A whole `wyrd` source selects every built-in except `publish`, which
    /// retains content for a step's successors and is selected only by name.
    /// A name under a selected `mcp` source's `<name>.` prefix is that
    /// server's tool, bound as each attempt starts, and is skipped here.
    /// Pure: no IO.
    ///
    /// # Errors
    /// Returns the refusal text when a name is no built-in, `tool_names`
    /// repeats one, or two `mcp` sources select the same Card name without
    /// both naming the same exact version, so their qualified tool names
    /// could collide.
    pub fn builtin_tools(&self) -> Result<Vec<BuiltinTool>, String> {
        self.selected().map(|(tools, _)| tools)
    }

    /// What each `mcp` source selects, in source order, with the
    /// `tool_names` entries under its `<name>.` prefix. Sources naming the
    /// same exact version are one selection: the union of their `only`
    /// names, or the whole catalog when either selects it. Pure: no IO; the
    /// host resolves each against the registered server as each attempt
    /// starts.
    ///
    /// # Errors
    /// Returns the refusal text of [`Self::builtin_tools`].
    pub fn mcp_selections(&self) -> Result<Vec<McpSelection>, String> {
        self.selected().map(|(_, sources)| sources)
    }

    /// The built-in and `mcp` selections of `tool_names` and
    /// `tool_sources` together.
    ///
    /// # Errors
    /// Returns the refusal text [`Self::builtin_tools`] documents.
    fn selected(&self) -> Result<(Vec<BuiltinTool>, Vec<McpSelection>), String> {
        let builtin = |name: &str| {
            BuiltinTool::from_name(name).ok_or_else(|| format!("{name} is not a built-in tool"))
        };
        let mut tools = Vec::with_capacity(self.tool_names.len());
        let mut sources: Vec<McpSelection> = Vec::new();
        for name in &self.tool_names {
            if self.tool_sources.iter().any(|source| source.owns(name)) {
                continue;
            }
            let tool = builtin(name)?;
            if tools.contains(&tool) {
                return Err(format!("{name} is selected more than once"));
            }
            tools.push(tool);
        }
        for source in &self.tool_sources {
            let only = match source {
                ToolSource::Wyrd { only } => only,
                ToolSource::Mcp {
                    name,
                    version,
                    only,
                } => {
                    if let Some(earlier) = sources.iter_mut().find(|s| s.name == *name) {
                        // Only the same explicit version is certainly the
                        // same registration; anything else could bind two
                        // Cards under one qualified name.
                        if version.is_none() || earlier.version != *version {
                            return Err(format!("mcp source {name} is selected more than once"));
                        }
                        earlier.only = match (earlier.only.take(), only) {
                            (Some(mut names), Some(more)) => {
                                names.extend(more.iter().cloned());
                                Some(names)
                            }
                            _ => None,
                        };
                        continue;
                    }
                    let prefix = format!("{name}.");
                    sources.push(McpSelection {
                        name: name.clone(),
                        version: version.clone(),
                        only: only.clone(),
                        named: self
                            .tool_names
                            .iter()
                            .filter_map(|tool| tool.strip_prefix(&prefix))
                            .map(str::to_owned)
                            .collect(),
                    });
                    continue;
                }
            };
            let selected = match only {
                Some(names) => names
                    .iter()
                    .map(|name| builtin(name))
                    .collect::<Result<Vec<_>, _>>()?,
                None => BuiltinTool::ALL
                    .into_iter()
                    .filter(|tool| *tool != BuiltinTool::Publish)
                    .collect(),
            };
            for tool in selected {
                if !tools.contains(&tool) {
                    tools.push(tool);
                }
            }
        }
        Ok((tools, sources))
    }
}

/// One tool catalog an Agent selects whole, optionally narrowed to exact
/// tool names.
///
/// Selection is authoring convenience only: every call still needs its own
/// `tool:invoke` grant and the tool's resource permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolSource {
    /// The server's own built-in catalog, run in-process under the
    /// invocation's accepted caller. Never inferred from a URL or a name.
    Wyrd {
        /// Exact built-in names to select instead of the whole catalog.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only: Option<Vec<String>>,
    },
    /// A registered external `Mcp` Card's catalog, reached through its
    /// registered connection; its tools are named `<name>.<tool>`.
    Mcp {
        /// The `Mcp` Card name.
        #[cfg_attr(feature = "server", schema(value_type = String))]
        name: CardName,
        /// The exact version; omitted, the tenant's latest Active version is
        /// resolved once as each attempt starts and kept for all its calls.
        /// A later attempt, a recovered run or a new invocation resolves
        /// again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
        version: Option<VersionBlock>,
        /// Exact upstream tool names to select instead of the whole catalog.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only: Option<Vec<String>>,
    },
}

/// What one `mcp` source selects of its server's catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSelection {
    /// The `Mcp` Card name.
    pub name: CardName,
    /// The exact version; `None` resolves the latest Active one.
    pub version: Option<VersionBlock>,
    /// The source's `only` names; `None` selects the whole catalog.
    pub only: Option<Vec<String>>,
    /// Upstream names `tool_names` selects under this source's prefix.
    pub named: Vec<String>,
}

impl McpSelection {
    /// The upstream names this selection requires the server to offer, each
    /// once: its `only` names, then its `tool_names` entries.
    #[must_use]
    pub fn required(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for name in self.only.iter().flatten().chain(&self.named) {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        names
    }

    /// Whether the upstream tool `name` is selected: any tool of a whole
    /// catalog, otherwise only a [required](Self::required) one.
    #[must_use]
    pub fn selects(&self, name: &str) -> bool {
        self.only.is_none() || self.required().contains(&name)
    }
}

impl ToolSource {
    /// Whether the qualified tool `name` belongs to this source: never for
    /// `wyrd`, whose tools are the built-ins, and for `mcp` any name under
    /// its `<name>.` prefix.
    #[must_use]
    pub fn owns(&self, name: &str) -> bool {
        match self {
            Self::Wyrd { .. } => false,
            Self::Mcp { name: source, .. } => name
                .strip_prefix(source.as_str())
                .is_some_and(|rest| rest.len() > 1 && rest.starts_with('.')),
        }
    }
}

/// The form an inline Agent Prompt takes once decoded from its authored
/// wire form.
pub trait PromptForm:
    std::fmt::Debug + Clone + PartialEq + schemars::JsonSchema + Send + Sync + 'static
{
    /// The decoded Prompt.
    type Prompt: std::fmt::Debug
        + Clone
        + PartialEq
        + Serialize
        + serde::de::DeserializeOwned
        + schemars::JsonSchema
        + Send
        + Sync;

    /// This form of `authored`.
    ///
    /// # Errors
    /// Returns the compiler's refusal when the form compiles.
    fn from_authored(
        authored: skald_spec::AuthoredPrompt,
    ) -> Result<Self::Prompt, skald_spec::SkaldError>;
}

/// The executable form: an inline Prompt compiles into the
/// [`skald_spec::Prompt`] an execution runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct Compiled;

impl PromptForm for Compiled {
    type Prompt = skald_spec::Prompt;

    /// Compiles `authored` through
    /// [`compile_prompt`](crate::card::prompt::compile_prompt), so a named
    /// `response_format` resolves exactly as in a Prompt Card.
    fn from_authored(
        authored: skald_spec::AuthoredPrompt,
    ) -> Result<skald_spec::Prompt, skald_spec::SkaldError> {
        crate::card::prompt::compile_prompt(&authored)
    }
}

/// The descriptive form: an inline Prompt stays the
/// [`skald_spec::AuthoredPrompt`] that was written, structurally decoded and
/// never compiled, rendered, or executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct Authored;

impl PromptForm for Authored {
    type Prompt = skald_spec::AuthoredPrompt;

    /// Keeps `authored` as written.
    fn from_authored(
        authored: skald_spec::AuthoredPrompt,
    ) -> Result<skald_spec::AuthoredPrompt, skald_spec::SkaldError> {
        Ok(authored)
    }
}

/// Decodes the Agent's Prompt reference, converting an inline Prompt
/// through [`PromptForm::from_authored`].
///
/// # Errors
/// Returns the deserializer's error for an undecodable reference and the
/// compiler's refusal for an inline Prompt that compiles.
fn inline_prompt<'de, D: serde::Deserializer<'de>, F: PromptForm>(
    deserializer: D,
) -> Result<InlineableRef<F::Prompt>, D::Error> {
    Ok(
        match InlineableRef::<skald_spec::AuthoredPrompt>::deserialize(deserializer)? {
            InlineableRef::Inline(prompt) => InlineableRef::Inline(Box::new(
                F::from_authored(*prompt).map_err(serde::de::Error::custom)?,
            )),
            InlineableRef::Ref(card) => InlineableRef::Ref(card),
            InlineableRef::Sibling { sibling } => InlineableRef::Sibling { sibling },
            InlineableRef::Path(path) => InlineableRef::Path(path),
        },
    )
}

fn is_default_run_config(config: &AgentRunConfigSpec) -> bool {
    config == &AgentRunConfigSpec::default()
}

/// Local typed holder for a Wyrd Agent Card envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentCard {
    /// User-authored card name.
    pub name: String,
    /// Exact card version.
    pub version: String,
    /// Server-assigned card UID, empty before registration.
    pub uid: String,
    /// Queryable labels.
    pub labels: Labels,
    /// Free-form annotations.
    pub annotations: Annotations,
    /// Agent Card spec body.
    pub spec: AgentSpec,
    /// Derived prompt cascade children.
    pub cascade_children: Vec<CardRef>,
    /// Local creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl AgentCard {
    /// Convert this typed holder into the shared Wyrd `Card` envelope.
    ///
    /// # Errors
    /// Returns validation errors for invalid identity fields.
    pub fn to_envelope(&self) -> Result<Card, WyrdError> {
        self.spec.validate()?;
        Ok(Card {
            api_version: ApiVersion::v1(),
            kind: CardKind::Agent,
            metadata: EnvelopeMetadata {
                name: card_name("metadata.name", &self.name)?,
                version: Some(version_block("metadata.version", &self.version)?.into()),
                bump: None,
                uid: optional_card_uid(&self.uid)?,
                labels: self.labels.clone(),
                annotations: self.annotations.clone(),
                spec_hash: None,
                artifact_hash: None,
                origin: None,
            },
            spec: Spec::Agent(self.spec.clone()),
            relationships: Relationships::default(),
            status: None,
        })
    }

    /// Convert a shared Wyrd `Card` envelope into a typed Agent Card holder.
    ///
    /// # Errors
    /// Returns validation errors when the envelope is not an Agent Card.
    pub fn from_envelope(card: Card) -> Result<Self, WyrdError> {
        if card.api_version.as_str() != ApiVersion::V1 {
            return Err(validation_error(format!(
                "expected apiVersion wyrd/v1, got {}",
                card.api_version
            )));
        }
        if card.kind != CardKind::Agent {
            return Err(validation_error(format!(
                "expected kind Agent, got {}",
                card.kind.wire_name()
            )));
        }

        let Spec::Agent(spec) = card.spec else {
            return Err(validation_error("Agent Card spec must be an Agent spec"));
        };
        spec.validate()?;

        let cascade_children = derive_cascade_children(&spec);
        Ok(Self {
            name: card.metadata.name.to_string(),
            version: card
                .metadata
                .resolved_pin()
                .map(ToString::to_string)
                .ok_or_else(|| {
                    validation_error("Agent Card envelope missing resolved version pin")
                })?,
            uid: card
                .metadata
                .uid
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            labels: card.metadata.labels,
            annotations: card.metadata.annotations,
            spec,
            cascade_children,
            created_at: Utc::now(),
        })
    }

    /// Convert this Agent Card identity into a `CardRef`.
    ///
    /// # Errors
    /// Returns validation errors for invalid identity fields.
    pub fn card_ref(&self) -> Result<CardRef, WyrdError> {
        Ok(CardRef {
            kind: CardKind::Agent,
            name: card_name("metadata.name", &self.name)?,
            version: version_block("metadata.version", &self.version)?,
            uid: optional_card_uid(&self.uid)?,
        })
    }
}

impl Serialize for AgentCard {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_envelope()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentCard {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let card = Card::deserialize(deserializer)?;
        Self::from_envelope(card).map_err(serde::de::Error::custom)
    }
}

/// Return card refs declared by an agent for cascade and scope traversal.
fn derive_cascade_children(spec: &AgentSpec) -> Vec<CardRef> {
    spec.prompt.as_card_ref().cloned().into_iter().collect()
}

fn card_name(field: &str, value: &str) -> Result<CardName, WyrdError> {
    CardName::new(value)
        .map_err(|error| validation_error(format!("{field} must be a valid CardName: {error}")))
}

fn version_block(field: &str, value: &str) -> Result<VersionBlock, WyrdError> {
    VersionBlock::parse(value)
        .map_err(|error| validation_error(format!("{field} must be a semantic version: {error}")))
}

fn optional_card_uid(value: &str) -> Result<Option<CardUid>, WyrdError> {
    if value.is_empty() {
        return Ok(None);
    }
    CardUid::new(value)
        .map(Some)
        .map_err(|error| validation_error(format!("metadata.uid is invalid: {error}")))
}

fn validation_error(detail: impl Into<String>) -> WyrdError {
    let detail = detail.into();
    WyrdError::AgentValidation {
        message: detail.clone(),
        details: serde_json::json!({ "detail": detail }),
    }
}

#[cfg(test)]
mod agent_spec_tests {
    use std::collections::BTreeMap;

    use chrono::Utc;

    use crate::card::agent::{AgentCard, AgentRunConfigSpec, AgentSpec};
    use crate::envelope::CardKind;
    use crate::reference::{CardRef, InlineableRef};

    fn prompt() -> skald_spec::Prompt {
        skald_spec::Prompt::new(
            skald_spec::ProviderRequest::OpenAiChatCompletion(skald_spec::OpenAiChatRequest {
                model: "gpt-4o-mini".to_owned(),
                messages: vec![skald_spec::OpenAiChatMessage {
                    role: "user".to_owned(),
                    content: Some(skald_spec::wire::openai_chat::OpenAiMessageContent::Text(
                        "plan".to_owned(),
                    )),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                    refusal: None,
                    annotations: Vec::new(),
                    audio: None,
                }],
                response_format: None,
                stream: None,
                stream_options: None,
                tools: None,
                tool_choice: None,
                parallel_tool_calls: None,
                settings: skald_spec::OpenAiChatSettings::default(),
            }),
            "gpt-4o-mini",
        )
        .expect("static prompt is valid")
    }

    /// An inline Prompt and the run config round-trip through Agent spec JSON
    /// as the bare authored Prompt, with no `inline` tag or `value` wrapper.
    ///
    /// # Panics
    /// Panics when the spec does not round-trip or serializes a wrapper.
    #[test]
    fn agent_spec_inline_prompt_roundtrips() {
        let spec = AgentSpec {
            prompt: InlineableRef::from(prompt()),
            execution_route: crate::card::agent::ExecutionRoute::Native {},
            tool_names: vec!["search_docs".to_owned()],
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_iterations: Some(7),
                tool_concurrency_cap: Some(2),
                session_recent_limit: Some(5),
                timeout_ms: Some(1_500),
                max_context_tokens: Some(128_000),
                context_overflow: Some(crate::card::agent::ContextOverflow::Stop),
                compact_at_percent: Some(80),
            },
            verified_by: Vec::new(),
        };

        let json = serde_json::to_string(&spec).expect("serialize");
        let decoded: AgentSpec = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(decoded, spec);
        assert!(json.contains("session_recent_limit"));
        assert!(!json.contains(r#""kind":"inline""#));
        assert!(!json.contains(r#""value":"#));
    }

    /// A Prompt CardRef in an Agent spec serializes with one `version` field
    /// and its real `kind`, never a `card` tag, `value` wrapper, or version
    /// requirement.
    ///
    /// # Panics
    /// Panics when an identity field is invalid, the spec does not round-trip,
    /// or the YAML carries a removed spelling.
    #[test]
    fn agent_spec_card_prompt_uses_single_version_field() {
        let spec = AgentSpec {
            prompt: InlineableRef::from(CardRef {
                kind: CardKind::Prompt,
                name: "planner-prompt".parse().expect("valid card name"),
                version: "0.3.0".parse().expect("valid version"),
                uid: None,
            }),
            execution_route: crate::card::agent::ExecutionRoute::Native {},
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        };

        let yaml = serde_yaml::to_string(&spec).expect("serialize");
        let decoded: AgentSpec = serde_yaml::from_str(&yaml).expect("deserialize");

        assert_eq!(decoded, spec);
        assert!(yaml.contains("version: 0.3.0"));
        assert!(yaml.contains("kind: Prompt"));
        assert!(!yaml.contains("kind: card"));
        assert!(!yaml.contains("value:"));
        assert!(!yaml.contains(&format!("{}{}", "version", "_req")));
        assert!(!yaml.contains(&format!("{}{}", "version: ", "^")));
    }

    /// A local Agent Card projects to the shared envelope with no spec hash,
    /// relationships, or status, which only the server derives, and its JSON
    /// round-trips the spec.
    ///
    /// # Panics
    /// Panics when the envelope or JSON carries server-derived state or the
    /// Card does not round-trip.
    #[test]
    fn agent_card_uses_the_shared_envelope_without_client_derived_state() {
        let card = AgentCard {
            name: "planner".to_owned(),
            version: "0.3.0".to_owned(),
            uid: "018f90f5-8e1b-7c4a-a834-4d2d4df6e9c2".to_owned(),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            spec: AgentSpec {
                prompt: InlineableRef::from(prompt()),
                execution_route: crate::card::agent::ExecutionRoute::Native {},
                tool_names: Vec::new(),
                tool_sources: Vec::new(),
                run_config: AgentRunConfigSpec::default(),
                verified_by: Vec::new(),
            },
            cascade_children: Vec::new(),
            created_at: Utc::now(),
        };

        let envelope = card.to_envelope().expect("agent identity is valid");
        assert!(envelope.metadata.spec_hash.is_none());
        assert!(envelope.relationships.outbound.is_empty());
        assert!(envelope.status.is_none());

        let serialized = serde_json::to_value(&card).expect("agent card serializes");
        assert_eq!(serialized["relationships"], serde_json::json!({}));
        assert!(serialized.get("status").is_none());
        assert!(serialized["metadata"].get("specHash").is_none());

        let restored: AgentCard =
            serde_json::from_value(serialized).expect("agent card round trips");
        assert_eq!(restored.name, card.name);
        assert_eq!(restored.spec, card.spec);
    }

    /// Tool sources decode from the tagged authored form, serialize exactly
    /// as authored, and select built-ins as one deduplicated union with
    /// `tool_names`; a whole `wyrd` source leaves `publish` to explicit
    /// selection, and unknown fields, unknown built-ins, and a repeated
    /// `mcp` name are refused.
    ///
    /// # Panics
    /// Panics when a source does not round-trip, selects the wrong tools,
    /// or a refused shape is admitted.
    #[test]
    fn tool_sources_round_trip_and_select_builtins() {
        use serde_json::{Value, json};

        use crate::card::agent::BuiltinTool;

        let agent = |names: Value, sources: Value| -> Result<AgentSpec, serde_json::Error> {
            let mut authored = json!({
                "prompt": {"kind": "Prompt", "name": "review", "version": "1.0.0"},
                "execution_route": {"kind": "native"},
            });
            if names != json!([]) {
                authored["tool_names"] = names;
            }
            authored["tool_sources"] = sources;
            serde_json::from_value(authored)
        };
        let sources = json!([
            {"kind": "wyrd"},
            {"kind": "mcp", "name": "mlflow"},
            {"kind": "mcp", "name": "tracker", "version": "1.0.0", "only": ["search_runs"]},
        ]);
        let spec = agent(json!(["fs.read", "mlflow.search_runs"]), sources.clone())
            .expect("sources decode");
        assert_eq!(
            serde_json::to_value(&spec).expect("encodes")["tool_sources"],
            sources,
            "sources serialize exactly as authored"
        );
        let tools = spec.builtin_tools().expect("selects");
        assert_eq!(tools[0], BuiltinTool::FsRead, "tool_names come first");
        assert_eq!(tools.len(), BuiltinTool::ALL.len() - 1, "each tool once");
        assert!(!tools.contains(&BuiltinTool::Publish));
        assert!(!spec.publishes());
        let selections = spec.mcp_selections().expect("selects");
        assert_eq!(selections.len(), 2, "one selection per mcp source");
        assert!(
            selections[0].selects("delete_run") && selections[0].required() == ["search_runs"],
            "a whole catalog selects any tool and requires the named one"
        );
        assert!(
            selections[1].selects("search_runs") && !selections[1].selects("delete_run"),
            "only narrows to exact upstream names"
        );

        let narrowed = agent(
            json!(["cards.get"]),
            json!([{"kind": "wyrd", "only": ["cards.get", "publish"]}]),
        )
        .expect("narrowed source decodes");
        assert_eq!(
            narrowed.builtin_tools().expect("selects"),
            vec![BuiltinTool::CardsGet, BuiltinTool::Publish]
        );
        assert!(narrowed.publishes());

        for (names, sources, why) in [
            (
                json!([]),
                json!([{"kind": "wyrd", "only": ["http.fetch"]}]),
                "an unknown built-in",
            ),
            (
                json!(["mlflow.search_runs"]),
                json!([{"kind": "wyrd"}]),
                "an unselected source's tool",
            ),
            (
                json!([]),
                json!([{"kind": "mcp", "name": "mlflow"}, {"kind": "mcp", "name": "mlflow", "version": "2.0.0"}]),
                "a repeated mcp name",
            ),
        ] {
            let spec = agent(names, sources).expect("decodes");
            assert!(spec.builtin_tools().is_err(), "{why} is refused");
        }
        for sources in [
            json!([{"kind": "wyrd", "url": "http://localhost/mcp"}]),
            json!([{"kind": "mcp"}]),
            json!([{"kind": "http", "name": "mlflow"}]),
            json!([{"kind": "mcp", "name": "mlflow", "version": "^1"}]),
        ] {
            assert!(
                agent(json!([]), sources.clone()).is_err(),
                "{sources} is refused"
            );
        }
    }

    /// Two `mcp` sources naming the same explicit exact version are one
    /// selection of that registration: disjoint and overlapping `only` lists
    /// select each tool once, and a whole-catalog entry keeps the whole
    /// catalog. Sources that could bind different Cards under one name are
    /// still refused.
    ///
    /// # Panics
    /// Panics when a compatible repeat is refused or selects a tool twice,
    /// or a competing identity is admitted.
    #[test]
    fn same_exact_mcp_source_selections_form_a_union() {
        use serde_json::{Value, json};

        let selections = |sources: Value| {
            serde_json::from_value::<AgentSpec>(json!({
                "prompt": {"kind": "Prompt", "name": "review", "version": "1.0.0"},
                "execution_route": {"kind": "native"},
                "tool_sources": sources,
            }))
            .expect("sources decode")
            .mcp_selections()
        };
        let exact = |only: Value| json!({"kind": "mcp", "name": "mlflow", "version": "1.0.0", "only": only});

        let disjoint = selections(json!([
            exact(json!(["search_runs"])),
            exact(json!(["get_run"]))
        ]))
        .expect("disjoint narrowing of one exact source is a union");
        assert_eq!(disjoint.len(), 1, "one registration, one selection");
        assert_eq!(disjoint[0].required(), ["search_runs", "get_run"]);
        assert!(!disjoint[0].selects("delete_run"));

        let overlapping = selections(json!([
            exact(json!(["search_runs", "get_run"])),
            exact(json!(["get_run", "delete_run"])),
        ]))
        .expect("overlapping narrowing of one exact source is a union");
        assert_eq!(overlapping.len(), 1);
        assert_eq!(
            overlapping[0].required(),
            ["search_runs", "get_run", "delete_run"],
            "each selected tool once"
        );

        let whole = selections(json!([
            exact(json!(["search_runs"])),
            {"kind": "mcp", "name": "mlflow", "version": "1.0.0"},
        ]))
        .expect("a whole-catalog repeat is a union");
        assert!(whole.len() == 1 && whole[0].selects("delete_run"));

        for (sources, why) in [
            (
                json!([exact(json!(["search_runs"])), {"kind": "mcp", "name": "mlflow", "version": "2.0.0"}]),
                "two versions under one name",
            ),
            (
                json!([{"kind": "mcp", "name": "mlflow"}, {"kind": "mcp", "name": "mlflow"}]),
                "a repeated unversioned source",
            ),
        ] {
            assert!(selections(sources).is_err(), "{why} is refused");
        }
    }

    /// T01: an Agent carries a Prompt in either authored form, inline or by
    /// reference, plus one required execution route of exactly two shapes;
    /// removed route spellings, route fields on a Prompt, and partial routes
    /// are refused.
    ///
    /// # Panics
    /// Panics when a valid Agent shape is refused or round-trips differently,
    /// or a refused shape decodes.
    #[test]
    fn agent_prompt_execution_contract() {
        use serde_json::{Value, json};

        use crate::card::agent::ExecutionRoute;

        let portable = json!({
            "provider": "openai",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "{{question}}"}],
            "response_format": {"type": "object", "properties": {"answer": {"type": "string"}}},
        });
        let native = json!({
            "provider": "anthropic",
            "model": "claude-sonnet-5",
            "format": "messages",
            "body": {"max_tokens": 64, "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]},
        });
        let reference = json!({"kind": "Prompt", "name": "support-answer", "version": "1.0.0"});
        let gateway = json!({"kind": "wyrd_gateway", "deployment": "openai-primary"});
        let agent = |prompt: &Value, route: Value| json!({"prompt": prompt, "execution_route": route, "run_config": {"max_iterations": 5}});

        for (prompt, route) in [
            (&portable, gateway.clone()),
            (&native, json!({"kind": "native"})),
            (&reference, gateway.clone()),
        ] {
            let authored = agent(prompt, route);
            let spec: AgentSpec = serde_json::from_value(authored.clone()).expect("agent decodes");
            assert_eq!(
                serde_json::to_value(&spec).expect("agent encodes"),
                authored,
                "the agent serializes exactly as authored"
            );
        }
        let spec: AgentSpec =
            serde_json::from_value(agent(&portable, gateway.clone())).expect("agent decodes");
        assert_eq!(
            spec.execution_route,
            ExecutionRoute::WyrdGateway {
                deployment: "openai-primary".parse().expect("deployment name")
            }
        );
        let InlineableRef::Inline(prompt) = &spec.prompt else {
            panic!("an inline prompt stays inline");
        };
        assert!(matches!(
            prompt.response_type,
            skald_spec::ResponseType::JsonSchema { .. }
        ));
        assert_eq!(prompt.variables, vec!["question"]);

        let refused = |authored: Value, why: &str| {
            assert!(
                serde_json::from_value::<AgentSpec>(authored).is_err(),
                "{why} is refused"
            );
        };
        refused(
            json!({"prompt": portable, "run_config": {}}),
            "a missing execution_route",
        );
        refused(
            json!({"prompt": portable, "execution_route": {"kind": "native"}, "llm_route": {"kind": "native"}}),
            "an llm_route field",
        );
        refused(
            agent(
                &portable,
                json!({"kind": "ext_gateway", "base_url": "https://gw.example.com"}),
            ),
            "an ext_gateway route",
        );
        refused(
            agent(
                &portable,
                json!({"kind": "native", "deployment": "openai-primary"}),
            ),
            "a native route with a deployment",
        );
        refused(
            agent(&portable, json!({"kind": "wyrd_gateway"})),
            "a gateway route without a deployment",
        );
        refused(
            agent(
                &portable,
                json!({"kind": "wyrd_gateway", "deployment": "openai/gpt-4o"}),
            ),
            "a model address as a deployment",
        );
        let mut routed_prompt = portable.clone();
        routed_prompt["deployment"] = json!("openai-primary");
        refused(
            agent(&routed_prompt, gateway.clone()),
            "a Prompt deployment field",
        );
        let mut mixed = portable;
        mixed["format"] = json!("chat_completion");
        mixed["body"] = json!({"messages": []});
        refused(agent(&mixed, gateway), "a mixed portable/native Prompt");
    }

    /// Context budget settings default to omitted in the durable spec,
    /// round-trip through JSON/YAML with snake_case `context_overflow`, and
    /// reject zero budgets or out-of-range trigger percentages at both
    /// `validate()` and Card envelope decoding.
    ///
    /// # Panics
    /// Panics when defaults, round-trips, or validation rejections disagree
    /// with the context-budget contract.
    #[test]
    fn context_budget_run_config_contract_and_validation() {
        use serde_json::json;

        use crate::card::agent::{
            ContextOverflow, DEFAULT_COMPACT_AT_PERCENT, DEFAULT_CONTEXT_OVERFLOW,
            DEFAULT_MAX_CONTEXT_TOKENS,
        };
        use crate::envelope::Spec;

        assert_eq!(DEFAULT_MAX_CONTEXT_TOKENS, 300_000);
        assert_eq!(DEFAULT_CONTEXT_OVERFLOW, ContextOverflow::Compact);
        assert_eq!(DEFAULT_COMPACT_AT_PERCENT, 90);
        assert_eq!(ContextOverflow::default(), ContextOverflow::Compact);

        let default_spec: AgentSpec = AgentSpec {
            prompt: InlineableRef::from(prompt()),
            execution_route: crate::card::agent::ExecutionRoute::Native {},
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        };
        default_spec.validate().expect("default spec is valid");
        let default_yaml = serde_yaml::to_string(&default_spec).expect("serialize");
        assert!(
            !default_yaml.contains("run_config"),
            "default run_config stays omitted: {default_yaml}"
        );

        let configured = AgentRunConfigSpec {
            max_context_tokens: Some(64_000),
            context_overflow: Some(ContextOverflow::Stop),
            compact_at_percent: Some(75),
            ..Default::default()
        };
        configured.validate().expect("valid overrides pass");
        let yaml = serde_yaml::to_string(&configured).expect("serialize");
        assert!(yaml.contains("max_context_tokens: 64000"));
        assert!(yaml.contains("context_overflow: stop"));
        assert!(yaml.contains("compact_at_percent: 75"));
        let decoded: AgentRunConfigSpec = serde_yaml::from_str(&yaml).expect("deserialize");
        assert_eq!(decoded, configured);

        for boundary in [1_u8, 100_u8] {
            AgentRunConfigSpec {
                max_context_tokens: Some(1),
                compact_at_percent: Some(boundary),
                ..Default::default()
            }
            .validate()
            .expect("boundary values are valid");
        }

        for (invalid, label) in [
            (
                AgentRunConfigSpec {
                    max_context_tokens: Some(0),
                    ..Default::default()
                },
                "zero max_context_tokens",
            ),
            (
                AgentRunConfigSpec {
                    compact_at_percent: Some(0),
                    ..Default::default()
                },
                "zero compact_at_percent",
            ),
            (
                AgentRunConfigSpec {
                    compact_at_percent: Some(101),
                    ..Default::default()
                },
                "compact_at_percent above 100",
            ),
        ] {
            let err = invalid.validate().expect_err(label);
            assert_eq!(err.code(), "WYRD_AGENT_422_VALIDATION", "{label}");

            let card_spec = json!({
                "prompt": {"kind": "Prompt", "name": "review", "version": "1.0.0"},
                "execution_route": {"kind": "native"},
                "run_config": invalid,
            });
            assert!(
                Spec::from_kind_and_value(&CardKind::Agent, card_spec).is_err(),
                "Spec::from_kind_and_value rejects {label}"
            );
        }

        assert!(
            serde_json::from_value::<AgentRunConfigSpec>(json!({
                "context_overflow": "truncate"
            }))
            .is_err(),
            "unknown context_overflow variant is rejected"
        );
    }
}
