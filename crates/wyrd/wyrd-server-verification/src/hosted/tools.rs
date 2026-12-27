//! The server's built-in Agent tools.
//!
//! [`HostedTools`] is the server [`AgentToolset`]: for each Agent step or check
//! attempt it materializes the declared workspace, or a private scratch-only
//! one, when a workspace tool needs it, then registers one [`Builtin`] per
//! declared tool bound to that invocation's accepted caller, workspace,
//! deadline, Python budget, and, for a step, its producer attempt.
//! Every call first authorizes and audits `tool:invoke` on the exact built-in
//! through the shared [`audit::authorize`] boundary, then dispatches to the
//! existing authorized owner: the Card read operations, the Bifrost catalog
//! service, Experiment [`Tracking`] reads, [`BoundedQuery`], the [`Workspace`], the [`Sandbox`], or the
//! execution's [`Publications`], keyed by the provider's tool call so a
//! repeated call returns its original receipt. Those
//! owners still enforce their own permissions, so a tool grant never implies
//! data access. A selected `mcp` source adds the registered server's own
//! tools as [`Remote`]s: the exact Card and its discovered definitions are
//! bound as each attempt opens its tools, and every call first authorizes and
//! audits `tool:invoke` on the exact Card UID and upstream tool, then goes
//! through [`crate::external_mcp::ExternalMcp`], which still enforces the
//! registration and its destination. Card, Bifrost, and Experiment read
//! descriptions and argument schemas are the MCP catalog's, so both surfaces
//! advertise one contract.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use monty_types::MontyObject;
use monty_types::format::StringRepr;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use skald_spec::{MediaFormat, MediaKind, MediaRef, MediaSource};
use skald_tool::{AgentTool, ToolError, ToolOutput, ToolRegistry};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tracing::Instrument as _;
use vala_verify::{
    ClaimRecording, PublicationHost, PublicationSource, PublishCall, Publisher, RunState,
};
use vala_verify_agent::{
    AgentToolset, CodeTool, ExternalBinding, ToolBridge, ToolLimits, ToolSession, carry_permit,
    hold_permit, tool_error,
};
use vala_verify_eval::{BlockError, CallInput, EvidenceReferences};
use wyrd_runtime::Permission;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::{BuiltinTool, ExternalTool, McpSelection};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{RunArtifactsQuery, RunQuery};
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{
    ArtifactFile, ArtifactFileRef, ArtifactSource, DownloadArtifactRequest, DownloadedArtifact,
    ExternalFile, ListArtifactFilesRequest, ListArtifactFilesResponse, ListCardsRequest,
    OpenArtifactRequest, OpenArtifactResult, OpenedContent, ReadKind,
};
use wyrd_spec::verification::execution::{
    Citation, InputDeclaration, Locator, Producer, PublicationKind,
};
use wyrd_spec::verification::{PublicationName, TaskId};

use super::HostedLimits;
use super::evidence::{Loaded, StoredFile, TenantEvidence, stored_digest, stored_format};
use super::inspection::{
    Delivered, Selection, bound_images, busy, decode_cursor, encode_cursor, page, refused,
};
use super::publications::Publications;
use super::sandbox::Sandbox;
use super::workspace::{OpenedFile, Search, View, Workspace, Workspaces};
use crate::control::service::ScribeRecording;
use crate::domain_state::VerificationState;
use crate::telemetry::{Envelope, Envelopes};
use wyrd_server_analytics::bifrost::service;
use wyrd_server_analytics::mcp_tools::{DescribeTableArguments, compact_entry};
use wyrd_server_analytics::query::collect::{BoundedQuery, QueryArguments};
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_registry::cards::list_cards_for;
use wyrd_server_registry::experiments::service::Tracking;
use wyrd_server_registry::mcp_tools::cards::GetCardArgs;
use wyrd_server_registry::mcp_tools::experiments::for_run;

/// Audit operation of every tool invocation decision.
const OPERATION: &str = "verification.tool.invoke";

/// Built-in tools for one verification's Agent steps.
pub struct HostedTools<W: ClaimRecording = ScribeRecording> {
    /// Server state the authorized owners read through.
    state: VerificationState,
    /// The verification's accepted caller; every tool call runs as it.
    caller: Caller,
    /// The verification's pinned evidence, for workspaces.
    evidence: Arc<TenantEvidence<W>>,
    /// Process-wide workspace admission.
    workspaces: Arc<Workspaces>,
    /// The process-wide Python sandbox.
    sandbox: Arc<Sandbox>,
    /// Python time left per Agent action, kept across its attempts so a
    /// retry never restores spent time.
    code_budgets: Mutex<BTreeMap<TaskId, Arc<Mutex<Duration>>>>,
    /// The execution state `publish` accepts into; `None` for tools bound
    /// to no execution, which cannot publish.
    execution: Option<Arc<RunState<W>>>,
    /// Limits in force.
    limits: HostedLimits,
    /// The execution's record of workspace, tool, and sandbox time.
    envelopes: Envelopes,
}

impl<W: ClaimRecording> HostedTools<W> {
    /// Tools running as `caller` over `evidence` for one execution; each
    /// action's Python budget starts full here and only ever shrinks.
    #[must_use]
    pub fn new(
        state: VerificationState,
        caller: Caller,
        evidence: Arc<TenantEvidence<W>>,
        workspaces: Arc<Workspaces>,
        sandbox: Arc<Sandbox>,
        limits: HostedLimits,
    ) -> Self {
        Self {
            state,
            caller,
            evidence,
            workspaces,
            sandbox,
            code_budgets: Mutex::new(BTreeMap::new()),
            execution: None,
            limits,
            envelopes: Envelopes::default(),
        }
    }

    /// These tools, publishing into the execution state `execution` writes.
    #[must_use]
    pub fn with_execution(mut self, execution: Arc<RunState<W>>) -> Self {
        self.execution = Some(execution);
        self
    }

    /// Time every workspace setup, tool call, and sandbox operation on
    /// `envelopes`, the execution's record, while benchmarking.
    #[must_use]
    pub fn timed(mut self, envelopes: Envelopes) -> Self {
        self.envelopes = envelopes;
        self
    }

    /// The Python budget of action `id`, created full on its first attempt.
    fn code_budget(&self, id: &TaskId) -> Arc<Mutex<Duration>> {
        Arc::clone(
            self.code_budgets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(self.limits.agent_code_budget))),
        )
    }
}

impl<W: ClaimRecording> HostedTools<W> {
    /// The servers `sources` select, bound as one attempt opens its tools:
    /// each source resolves its exact `Mcp` Card in the caller's tenant
    /// once, then discovers the server's tools and keeps the selected ones.
    /// A later attempt, or a resumed run, binds what is registered then.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when a Card is not registered or
    /// its server cannot be listed, or a selected tool is not offered.
    async fn pinned(&self, sources: &[McpSelection]) -> Result<Vec<Pinned>, BlockError> {
        let terminal = |source: &McpSelection, reason: String| BlockError::Terminal {
            reason: format!("mcp source {}: {reason}", source.name),
        };
        let tenant = self.caller.data_tenant_id;
        let mut pinned = Vec::with_capacity(sources.len());
        for source in sources {
            let external = &self.state.external_mcp;
            let card = external
                .resolve(tenant, &source.name, source.version.as_ref())
                .await
                .map_err(|error| terminal(source, error.to_string()))?;
            let mut tools = external
                .tools(tenant, &card)
                .await
                .map_err(|error| terminal(source, error.to_string()))?;
            if let Some(missing) = source
                .required()
                .into_iter()
                .find(|name| !tools.iter().any(|tool| tool.name == *name))
            {
                return Err(terminal(
                    source,
                    format!("the server offers no tool named {missing}"),
                ));
            }
            tools.retain(|tool| source.selects(&tool.name));
            pinned.push(Pinned { card, tools });
        }
        Ok(pinned)
    }
}

/// One registered server as an Agent action bound it.
struct Pinned {
    /// The exact `Mcp` Card, with its UID.
    card: CardRef,
    /// The selected tools as the server defined them when bound.
    tools: Vec<rmcp::model::Tool>,
}

#[async_trait]
impl<W: ClaimRecording> AgentToolset for HostedTools<W> {
    /// Materialize the workspace when a declared tool runs in one, then
    /// bind each declared tool to this attempt. `fs.write`, `code.run`, and
    /// `publish` alone get private scratch without a declared input mount.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when a filesystem reading tool is
    /// declared without a workspace or a scratch writer, or `publish` without a step `producer`
    /// or an execution to accept into, plus [`Self::pinned`] and
    /// [`Workspaces::open`] failures.
    async fn open(
        &self,
        id: &TaskId,
        workspace: &BTreeMap<String, CallInput>,
        deadline: Instant,
        tools: &[BuiltinTool],
        sources: &[McpSelection],
        producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let pinned = self.pinned(sources).await?;
        if workspace.is_empty()
            && tools.iter().any(|tool| tool.is_filesystem())
            && !tools.iter().any(|tool| tool.writes_scratch())
        {
            return Err(BlockError::Terminal {
                reason: "filesystem tools need a declared workspace".to_owned(),
            });
        }
        let publisher = if tools.contains(&BuiltinTool::Publish) {
            Some(Publisher::bind(self.execution.as_ref(), producer)?)
        } else {
            None
        };
        let workspace = if tools.iter().any(|tool| tool.uses_workspace()) {
            Some(Arc::new(
                self.envelopes
                    .time(
                        Envelope::Workspace,
                        self.workspaces.open(workspace, &self.evidence),
                    )
                    .await?,
            ))
        } else {
            None
        };
        let references = EvidenceReferences::new();
        let invocation = Arc::new(Invocation {
            evidence: Arc::clone(&self.evidence),
            references: references.clone(),
            producer: producer.cloned(),
            state: self.state.clone(),
            caller: self.caller.clone(),
            workspace,
            sandbox: Arc::clone(&self.sandbox),
            deadline,
            code_budget: self.code_budget(id),
            publisher,
            limits: self.limits,
            work: TaskTracker::new(),
            envelopes: self.envelopes.clone(),
            external: Arc::default(),
            delivered: Arc::default(),
        });
        #[cfg(test)]
        let invocation = pg_tests::pause_at_open(invocation).await;
        let registry = ToolRegistry::new();
        for &tool in tools {
            let (description, input_schema) = descriptor(tool);
            registry
                .register(Arc::new(Builtin {
                    tool,
                    description,
                    input_schema,
                    invocation: Arc::clone(&invocation),
                }))
                .map_err(|error| BlockError::Terminal {
                    reason: error.to_string(),
                })?;
        }
        let external = pinned
            .iter()
            .flat_map(|source| source.tools.iter().map(move |tool| (source, tool)))
            .filter_map(|(source, tool)| {
                let id = ExternalTool {
                    mcp_card_uid: source.card.uid.clone()?,
                    tool: tool.name.to_string(),
                };
                Some(ExternalBinding {
                    tool: id.clone(),
                    card: source.card.clone(),
                    inner: Arc::new(Remote {
                        name: format!("{}_{}", source.card.name, tool.name)
                            .replace(|c: char| !(c.is_ascii_alphanumeric() || c == '-'), "_"),
                        description: tool.description.as_deref().unwrap_or_default().to_owned(),
                        input_schema: Value::Object((*tool.input_schema).clone()),
                        output_schema: tool
                            .output_schema
                            .as_ref()
                            .map_or(Value::Null, |schema| Value::Object((**schema).clone())),
                        id,
                        card: source.card.clone(),
                        invocation: Arc::clone(&invocation),
                    }),
                })
            })
            .collect();
        let work = invocation.work.clone();
        Ok(ToolSession::new(
            registry,
            ToolLimits {
                max_result_bytes: self.limits.tool_result_max_bytes,
                max_argument_bytes: self.limits.tool_argument_max_bytes,
                max_calls: self.limits.agent_tool_max_calls,
            },
            Box::new(Arc::clone(&invocation)),
        )
        .with_settlement(async move {
            work.close();
            work.wait().await;
        })
        .with_references(references)
        .with_external(external)
        .with_code(invocation))
    }
}

/// One Agent step attempt's tool state; dropped with its session.
struct Invocation<W: ClaimRecording> {
    /// Server state.
    state: VerificationState,
    /// The accepted caller.
    caller: Caller,
    /// The attempt's workspace, when a declared tool needs one.
    workspace: Option<Arc<Workspace>>,
    /// The shared sandbox.
    sandbox: Arc<Sandbox>,
    /// When the engine cancels the attempt.
    deadline: Instant,
    /// Python time left for `code.run` in this action, shared with its
    /// other attempts.
    code_budget: Arc<Mutex<Duration>>,
    /// The attempt the files its tools read are attributed to.
    producer: Option<Producer>,
    /// The step attempt's publisher into its execution, when `publish` is
    /// declared.
    publisher: Option<Publisher<W>>,
    /// Limits in force.
    limits: HostedLimits,
    /// Blocking work the attempt's calls started; the session waits for it
    /// before releasing the workspace.
    work: TaskTracker,
    /// The execution's record of tool and sandbox time.
    envelopes: Envelopes,
    /// The evidence references this attempt's evidence views issue.
    references: EvidenceReferences,
    /// The execution's evidence reader, through which every Artifact file
    /// is listed and read under the caller's audited `card:read`.
    evidence: Arc<TenantEvidence<W>>,
    /// Files registered MCP servers returned to this attempt.
    external: Arc<ExternalFiles>,
    /// Process memory the content this attempt delivered to its model
    /// holds, returned with the session.
    delivered: Arc<Delivered>,
}

impl<W: ClaimRecording> Invocation<W> {
    /// Run `tool` with `args` as the accepted caller for provider tool call
    /// `call_id`, when it is known, timed as one [`Envelope::Tool`], keeping
    /// only its JSON value; `code.run` gets `bridge` for its nested
    /// `call_tool` requests.
    ///
    /// # Errors
    /// Returns [`Self::content`] failures.
    async fn call(
        &self,
        tool: BuiltinTool,
        call_id: Option<&str>,
        args: Value,
        bridge: Option<&ToolBridge>,
    ) -> Result<Value, ToolError> {
        self.content(tool, call_id, args, bridge)
            .await
            .map(|output| output.value)
    }

    /// [`Self::call`], keeping the media `artifacts.open` returns.
    ///
    /// # Errors
    /// Returns the tool-invoke denial before anything runs, then argument,
    /// domain authorization, and execution failures.
    async fn content(
        &self,
        tool: BuiltinTool,
        call_id: Option<&str>,
        args: Value,
        bridge: Option<&ToolBridge>,
    ) -> Result<ToolOutput, ToolError> {
        self.envelopes
            .time(Envelope::Tool, self.dispatch(tool, call_id, args, bridge))
            .await
    }

    /// Run built-in `tool` through [`Self::content`] on its own tracked task.
    ///
    /// A call from `code.run` arrives while the sandbox, the Agent loop, and
    /// the request that started the execution are still being polled on the
    /// same worker stack; awaiting the tool inline there stacks its work,
    /// such as query planning, on top of all of them. Its own task starts
    /// each tool on a fresh stack however deep its caller is. The task is
    /// tracked, so the session waits for it before releasing the workspace,
    /// and aborted when the call is dropped, so a deadline, cancellation, or
    /// stopped session still cancels the work as an inline call would. The
    /// call's concurrency permit moves into the task, so blocking work it
    /// starts keeps admission after the call is dropped.
    ///
    /// # Errors
    /// Returns [`Self::content`] failures, and [`ToolError::Invocation`]
    /// when the task panicked.
    async fn spawn(
        self: &Arc<Self>,
        tool: BuiltinTool,
        call_id: Option<&str>,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let call_id = call_id.map(str::to_owned);
        let running = Arc::clone(self);
        let task = self.work.spawn(
            carry_permit(
                async move { running.content(tool, call_id.as_deref(), args, None).await },
            )
            .in_current_span(),
        );
        AbortOnDropHandle::new(task)
            .await
            .map_err(|error| invocation(error.to_string()))?
    }

    /// Authorize `tool` for the accepted caller, then run it with `args`;
    /// only `artifacts.open` returns media beside its value.
    ///
    /// # Errors
    /// Returns the tool-invoke denial before anything runs, then argument,
    /// domain authorization, and execution failures.
    async fn dispatch(
        &self,
        tool: BuiltinTool,
        call_id: Option<&str>,
        args: Value,
        bridge: Option<&ToolBridge>,
    ) -> Result<ToolOutput, ToolError> {
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            &self.caller,
            &Permission::tool_invoke(tool),
            OPERATION,
            tool.as_str(),
        )
        .map_err(|error| tool_error(&error))?;
        let value = match tool {
            BuiltinTool::ArtifactsOpen => return self.open(parse(args)?).await,
            BuiltinTool::ArtifactsListFiles => self.list_files(parse(args)?).await,
            BuiltinTool::ArtifactsDownload => self.download(parse(args)?).await,
            BuiltinTool::ExperimentsSearchRuns => {
                let query: RunQuery = parse(args)?;
                to_value(
                    Tracking::new(self.state.registry(), &self.caller)
                        .search(&query)
                        .await,
                )
            }
            BuiltinTool::ExperimentsListArtifacts => {
                let Value::Object(args) = args else {
                    return Err(ToolError::InvalidInput(
                        "tool arguments must be one JSON object".to_owned(),
                    ));
                };
                let (run_id, query): (_, RunArtifactsQuery) =
                    for_run(Some(args), tool.as_str()).map_err(|error| tool_error(&error))?;
                to_value(
                    Tracking::new(self.state.registry(), &self.caller)
                        .artifacts(&run_id, &query)
                        .await,
                )
            }
            BuiltinTool::CardsList => {
                let request: ListCardsRequest = parse(args)?;
                to_value(list_cards_for(self.state.registry(), &self.caller, request).await)
            }
            BuiltinTool::CardsGet => {
                let args: GetCardArgs = parse(args)?;
                to_value(args.read(self.state.registry(), &self.caller).await)
            }
            BuiltinTool::BifrostListTables => {
                let Empty {} = parse(args)?;
                let tables = service::list_tables(
                    self.state.analytics(),
                    self.caller.clone(),
                    &wyrd_spec::vala::api::ListTablesQuery::default(),
                )
                .await
                .map_err(|error| tool_error(&error))?;
                Ok(json!({"tables": tables.iter().map(compact_entry).collect::<Vec<_>>()}))
            }
            BuiltinTool::BifrostDescribeTable => {
                let args: DescribeTableArguments = parse(args)?;
                to_value(
                    service::describe_table(
                        self.state.analytics(),
                        self.caller.clone(),
                        args.namespace,
                        args.name,
                    )
                    .await,
                )
            }
            BuiltinTool::BifrostQuery => {
                let args: QueryArguments = parse(args)?;
                args.validate()
                    .map_err(|invalid| ToolError::InvalidInput(invalid.reason.to_owned()))?;
                // Dropping the call (deadline, cancellation, or a stopped
                // session) cancels the query.
                let cancel = CancellationToken::new();
                let _cancel_on_drop = cancel.clone().drop_guard();
                BoundedQuery::new(self.state.analytics().clone())
                    .run(super::statement_caller(&self.caller), &args, &cancel)
                    .await
                    .map_err(|error| tool_error(&error))
            }
            BuiltinTool::FsSearch => {
                let workspace = self.workspace()?;
                let mut search: Search = parse(args)?;
                search.path = search.path.filter(|path| !path.is_empty());
                let reader = workspace.reader().await;
                let references = self.references.clone();
                self.blocking(move || reader.search(&search, &references))
                    .await?
            }
            BuiltinTool::FsList | BuiltinTool::FsRead => {
                let workspace = self.workspace()?;
                let args: FsArgs = parse(args)?;
                let reader = workspace.reader().await;
                let references = self.references.clone();
                self.blocking(move || match tool {
                    BuiltinTool::FsList => reader.list(&args.path),
                    _ if args.view == View::Evidence => {
                        reader.read_evidence(&args.path, args.start, &references)
                    }
                    _ => reader.read(&args.path, args.start),
                })
                .await?
            }
            BuiltinTool::FsExtract => {
                let workspace = self.workspace()?;
                let args: FsArgs = parse(args)?;
                let writer = workspace.writer().await;
                self.blocking(move || writer.extract(&args.path, &args.output_path))
                    .await?
            }
            BuiltinTool::FsWrite => {
                let workspace = self.workspace()?;
                let WriteArgs { path, content } = parse(args)?;
                let writer = workspace.writer().await;
                self.blocking(move || writer.write(&path, &content)).await?
            }
            BuiltinTool::CodeRun => {
                let CodeArgs { source } = parse(args)?;
                self.code(source, bridge).await
            }
            BuiltinTool::Publish => {
                let call_id = call_id.ok_or_else(|| {
                    invocation("publish runs only for a model's tool call".to_owned())
                })?;
                self.publish(call_id, parse(args)?).await
            }
        };
        value.map(ToolOutput::from)
    }

    /// `artifacts.list_files`: one page of exact Artifact `card`'s stored
    /// files in path order, under the caller's audited `card:read`, reading
    /// no byte of them.
    ///
    /// # Errors
    /// Returns the Card read refusal, a `cursor` refusal for a cursor
    /// another listing issued, and a malformed stored digest.
    async fn list_files(&self, request: ListArtifactFilesRequest) -> Result<Value, ToolError> {
        let inventory = self
            .evidence
            .artifact_inventory(&request.card)
            .await
            .map_err(blocked)?;
        let prefix = request.prefix.unwrap_or_default();
        let start = match &request.cursor {
            Some(cursor) => {
                let position: ListPosition = decode_cursor(cursor)?;
                if position.uid != inventory.uid || position.prefix != prefix {
                    return Err(refused(
                        "cursor",
                        "cursor",
                        "the cursor continues a different listing; repeat its card and prefix"
                            .to_owned(),
                    ));
                }
                std::ops::Bound::Excluded(position.after)
            }
            None => std::ops::Bound::Included(prefix.clone()),
        };
        let limit = page(request.limit) as usize;
        let mut matching = inventory
            .files
            .range((start, std::ops::Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(&prefix));
        let mut files = Vec::with_capacity(limit);
        for (path, entry) in matching.by_ref().take(limit) {
            let format = stored_format(entry);
            files.push(ArtifactFile {
                path: path.clone(),
                size_bytes: u64::try_from(entry.size_bytes).unwrap_or_default(),
                sha256: stored_digest(entry).ok_or_else(|| {
                    invocation("the Artifact file has a malformed stored digest".to_owned())
                })?,
                format,
                read_kinds: ReadKind::of(format),
            });
        }
        let next_cursor = match (matching.next(), files.last()) {
            (Some(_), Some(last)) => Some(encode_cursor(&ListPosition {
                uid: inventory.uid.clone(),
                prefix,
                after: last.path.clone(),
            })),
            _ => None,
        };
        to_value(Ok(ListArtifactFilesResponse { files, next_cursor }))
    }

    /// `artifacts.download`: copy one exact Artifact file into new `/work`
    /// file `destination` as its verified original.
    ///
    /// The file's size is admitted to the `/work` budget under
    /// [`Workspace::writer`], held until the copy is placed; its bytes stream
    /// through [`TenantEvidence`] into a staging file outside every mount,
    /// checked against the stored size and digest, and are renamed into
    /// place only then, so a failed transfer leaves nothing at
    /// `destination`.
    ///
    /// # Errors
    /// Returns the Card read refusal, a path the Artifact lacks,
    /// `destination` refusals, the `/work` budget refusal, and transfer
    /// failures.
    async fn download(&self, request: DownloadArtifactRequest) -> Result<Value, ToolError> {
        let (original, stored) = self.original(&request.card, &request.path).await?;
        let workspace = self.workspace()?;
        let writer = workspace.writer().await;
        let prepared = {
            let destination = request.destination.clone();
            self.blocking(move || writer.begin_download(&destination, stored.size))
                .await??
        };
        let staged = prepared
            .transfer(&self.evidence, &stored)
            .await
            .map_err(blocked)?;
        let placed = DownloadedArtifact {
            path: request.destination,
            card: original.card.clone(),
            artifact_path: original.path.clone(),
            size_bytes: stored.size,
            sha256: stored.sha256,
        };
        self.blocking(move || staged.place_download(stored.sha256, original))
            .await??;
        to_value(Ok(placed))
    }

    /// `artifacts.open`: one bounded selection of an Artifact file, a
    /// workspace file, or an admitted external file, with the source's
    /// digest and, when the bytes are an exact Artifact file's, that
    /// original, or the external file's provenance; an image's pixels are
    /// media.
    ///
    /// An Artifact source is read through [`TenantEvidence`], verified
    /// against its stored size and digest. A workspace `/inputs` file, or a
    /// `/work` file `artifacts.download` placed, reports its Artifact
    /// original only after a fresh audited `card:read` and only while its
    /// bytes still match that original. An external handle resolves only
    /// among the files this attempt's own remote calls admitted. Text units
    /// of an exact original carry the references a Verdict cites them by;
    /// an external file, or a `/work` file matching no original, says in
    /// `limitations` that nothing cites or retains it past the step.
    ///
    /// # Errors
    /// Returns the Card read refusal, workspace path refusals, an
    /// `external_source` refusal for a handle this attempt never received,
    /// and the selection refusals of [`Selection::read`].
    async fn open(&self, request: OpenArtifactRequest) -> Result<ToolOutput, ToolError> {
        // The source's charge travels with its bytes into the selection
        // worker and returns only when both drop, after the read or, for a
        // cancelled call, once the worker finishes.
        let (loaded, sha256, original, format, external, retained) = match &request.source {
            ArtifactSource::Artifact(file) => {
                let (original, stored) = self.original(&file.card, &file.path).await?;
                let loaded = self.evidence.source(&stored).await.map_err(blocked)?;
                let format = stored.listed;
                (loaded, stored.sha256, Some(original), format, None, true)
            }
            ArtifactSource::External { handle } => {
                let (file, format, loaded) = self.external.get(handle).ok_or_else(|| {
                    refused(
                        "external_source",
                        "source",
                        "no file a registered server returned to this step has that handle"
                            .to_owned(),
                    )
                })?;
                (loaded, file.sha256, None, format, Some(file), false)
            }
            ArtifactSource::Workspace { path } => {
                let workspace = self.workspace()?;
                let OpenedFile {
                    bytes,
                    charge,
                    format,
                    slot,
                } = {
                    let reader = workspace.reader().await;
                    let path = path.clone();
                    self.blocking(move || reader.opened(&path)).await??
                };
                let sha256 = Sha256Hex::digest(&bytes);
                let pinned = slot.is_some();
                let declared = slot.and_then(|slot| self.evidence.declared(&slot));
                let original = match (declared, self.workspace()?.downloaded(path, &sha256)) {
                    (
                        Some(InputDeclaration::Artifact {
                            artifact,
                            path: Some(file),
                        }),
                        _,
                    ) => {
                        let (original, stored) = self.original(&artifact, &file).await?;
                        (stored.sha256 == sha256).then_some(original)
                    }
                    (_, Some(downloaded)) => {
                        let (original, stored) =
                            self.original(&downloaded.card, &downloaded.path).await?;
                        (stored.sha256 == sha256).then_some(original)
                    }
                    _ => None,
                };
                let retained = original.is_some() || pinned;
                (
                    Arc::new(Loaded {
                        bytes,
                        charge: charge.unwrap_or_else(|| self.evidence.memory().empty_charge()),
                    }),
                    sha256,
                    original,
                    format,
                    None,
                    retained,
                )
            }
        };
        let size_bytes = u64::try_from(loaded.bytes.len()).unwrap_or(u64::MAX);
        let (result_max_bytes, extract_limits) =
            (self.limits.tool_result_max_bytes, self.limits.extract());
        let selection = request.selection;
        let memory = self.evidence.memory().clone();
        // Only verified originals enter persistent storage. External handles
        // and scratch copies retain their attempt-local lifetime.
        let index = retained.then(|| self.evidence.index());
        let selected = self
            .blocking(move || {
                Selection {
                    bytes: &loaded.bytes,
                    index: index.as_ref(),
                    sha256,
                    format,
                    result_max_bytes,
                    limits: extract_limits,
                    memory: &memory,
                }
                .read(selection)
            })
            .await??;
        let (mut content, mut charge) = (selected.content, selected.charge);
        let mut limitations = selected.limitations;
        if !retained {
            let reason = if external.is_some() {
                EXTERNAL_UNRETAINED
            } else {
                COPY_UNRETAINED
            };
            limitations.push(reason.to_owned());
        }
        if let Some(original) = &original {
            self.cite(original, &mut content, &selected.located, &mut charge)?;
        }
        self.delivered.keep(charge);
        let value = to_value(Ok(OpenArtifactResult {
            source: request.source,
            original,
            external,
            sha256,
            size_bytes,
            format,
            selection: selected.selection,
            content,
            next_cursor: selected.next_cursor,
            limitations,
        }))?;
        Ok(ToolOutput {
            value,
            media: selected.media.into_iter().collect(),
        })
    }

    /// Issue each citable part of `content`, read from exact Artifact file
    /// `original`, the reference a Verdict cites it by: the image's page or
    /// crop, each table row, or each text unit, at its `located` location,
    /// under the slot [`TenantEvidence::consume`] admits for the file, so
    /// the check accepts the citation and the outcome records the original
    /// it names. `charge`, the content's, grows by each reference ID before
    /// the ID is copied into `content`, so the returned IDs stay charged with
    /// the content they accompany; the citation the attempt stores for each
    /// is charged apart, by the workspace that keeps it.
    ///
    /// # Errors
    /// Returns a busy host stop when process memory cannot hold another
    /// reference or its ID, issuing neither; parts already referenced keep
    /// theirs, and `content` must then not be delivered.
    fn cite(
        &self,
        original: &ArtifactFileRef,
        content: &mut OpenedContent,
        located: &[Locator],
        charge: &mut ByteCharge,
    ) -> Result<(), ToolError> {
        let slot = self
            .evidence
            .consume(&original.card, &original.path, self.producer.as_ref());
        let references: Vec<&mut Option<String>> = match content {
            OpenedContent::Image(image) => vec![&mut image.reference],
            OpenedContent::Table(table) => table
                .rows
                .iter_mut()
                .map(|row| &mut row.reference)
                .collect(),
            OpenedContent::Text(text) => text
                .units
                .iter_mut()
                .map(|unit| &mut unit.reference)
                .collect(),
        };
        for (reference, locator) in references.into_iter().zip(located) {
            let citation = Citation {
                slot: slot.clone(),
                locator: Some(locator.clone()),
                quote: None,
            };
            let mut refused = false;
            let emit = |id: &str| {
                if charge.try_grow(id.len() as u64).is_err() {
                    refused = true;
                    return false;
                }
                *reference = Some(id.to_owned());
                true
            };
            match &self.workspace {
                Some(workspace) => {
                    workspace.issue(&self.references, &citation, emit)?;
                }
                None => {
                    self.references.issue_with(&citation, emit);
                }
            }
            if refused {
                return Err(busy());
            }
        }
        Ok(())
    }

    /// File `path` of exact Artifact `card`, after the caller's audited
    /// `card:read`, as the original it is and its stored metadata.
    ///
    /// # Errors
    /// Returns the Card read refusal and a path the Artifact lacks.
    async fn original(
        &self,
        card: &CardRef,
        path: &str,
    ) -> Result<(ArtifactFileRef, StoredFile), ToolError> {
        let inventory = self
            .evidence
            .artifact_inventory(card)
            .await
            .map_err(blocked)?;
        let stored = self
            .evidence
            .file_in(&inventory, Some(path))
            .map_err(blocked)?;
        let card = CardRef {
            uid: Some(inventory.uid.clone()),
            ..card.clone()
        };
        Ok((
            ArtifactFileRef {
                card,
                path: path.to_owned(),
            },
            stored,
        ))
    }

    /// Authorize the external tool `id` of the pinned `card` for the
    /// accepted caller, then call the registered server with `args`, timed
    /// as one [`Envelope::Tool`].
    ///
    /// The decision is made and audited before anything is sent, so a
    /// refused call reaches no server. The server's structured content, or
    /// else its text, is the value; its images are returned as media, and
    /// each embedded resource is admitted as an [`ExternalFile`] the value
    /// lists for `artifacts.open`.
    ///
    /// # Errors
    /// Returns the tool-invoke denial, the registration and connection
    /// failures of [`crate::external_mcp::ExternalMcp::call`], the
    /// failure the server reports, and the refusals of [`remote_output`]
    /// and [`ExternalFiles::admit`].
    async fn remote(
        &self,
        id: &ExternalTool,
        card: &CardRef,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            &self.caller,
            &Permission::tool_invoke(id.clone()),
            OPERATION,
            &format!("{}/{}", id.mcp_card_uid, id.tool),
        )
        .map_err(|error| tool_error(&error))?;
        let Value::Object(arguments) = args else {
            return Err(ToolError::InvalidInput(
                "tool arguments must be one JSON object".to_owned(),
            ));
        };
        let request =
            rmcp::model::CallToolRequestParams::new(id.tool.clone()).with_arguments(arguments);
        let result = self
            .envelopes
            .time(
                Envelope::Tool,
                self.state
                    .external_mcp
                    .call(self.caller.data_tenant_id, card, request),
            )
            .await
            .map_err(|error| tool_error(&error))?;
        let (result_max_bytes, limits) = (self.limits.tool_result_max_bytes, self.limits.extract());
        let memory = self.evidence.memory().clone();
        let (files, file_max_bytes) = (Arc::clone(&self.external), self.limits.file_max_bytes);
        let (mcp, tool) = (card.clone(), id.tool.clone());
        let delivered = Arc::clone(&self.delivered);
        self.blocking(move || {
            remote_output(
                result,
                result_max_bytes,
                limits,
                &memory,
                &delivered,
                |uri, mime_type, bytes| {
                    files.admit(Resource {
                        memory: &memory,
                        file_max_bytes,
                        mcp: &mcp,
                        tool: &tool,
                        uri,
                        mime_type,
                        bytes,
                    })
                },
            )
        })
        .await?
    }

    /// Retain `args`' source under its name for this step attempt, keyed by
    /// provider tool call `call_id`, and return the `{name, kind}` receipt
    /// once the live execution state holds it.
    ///
    /// # Errors
    /// Returns a Validation refusal for an invalid name or not exactly one
    /// source, plus [`Publications::path`] and [`Publications::json`]
    /// refusals.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when a path publication freezes the
    /// workspace path or when the accepted change must start the background
    /// flush.
    async fn publish(&self, call_id: &str, args: PublishArgs) -> Result<Value, ToolError> {
        let publisher = self
            .publisher
            .as_ref()
            .ok_or_else(|| invocation("this call cannot publish".to_owned()))?;
        let name = PublicationName::new(args.name).map_err(|error| tool_error(&error))?;
        let source =
            PublicationSource::select(args.path, args.value).map_err(|error| tool_error(&error))?;
        let (name, kind) = publisher.publish(self, call_id, name, source).await?;
        Ok(json!({"name": name, "kind": kind}))
    }

    /// Run `work` on the blocking pool, holding the calling tool's concurrency
    /// permit until it ends.
    ///
    /// The work is tracked, so the session waits for it before releasing
    /// the workspace: dropping the call ends only this wait, never the work,
    /// and any [`super::workspace::WorkspaceWriter`] or permit moved into
    /// `work` stays held until the work settles.
    ///
    /// # Errors
    /// Returns [`ToolError::Invocation`] when the blocking task panicked.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ToolError> {
        let permit = hold_permit();
        self.work
            .spawn_blocking(move || {
                let _permit = permit;
                work()
            })
            .await
            .map_err(|error| invocation(error.to_string()))
    }

    /// Run `source` with `/inputs` read-only and `/work` writable, charging
    /// its time to the action's Python budget.
    ///
    /// Time is reserved before waiting for `/work` or a worker, so
    /// concurrent calls never share the same remainder; the [`Reservation`]
    /// returns the unused part when the call ends or is cancelled. The
    /// operation deadline also bounds the wait for `/work` and the mount
    /// setup, which settles even when that deadline passes first. Each
    /// `/work` write takes [`Workspace::writer`] only for itself, so a
    /// program awaiting a nested `fs.extract` never holds the lock that
    /// extraction needs, and every writer sees the space the others left.
    ///
    /// # Errors
    /// Returns [`ToolError::Invocation`] when the budget is spent, the
    /// deadline passes, a mount cannot open, or the sandbox refuses or
    /// fails the code. Each keeps its [`BlockError`] as the typed cause, so
    /// the Agent session stops the invocation with it, busy for a capacity
    /// refusal, rather than handing the failure to the model.
    async fn code(&self, source: String, bridge: Option<&ToolBridge>) -> Result<Value, ToolError> {
        let workspace = Arc::clone(self.workspace()?);
        let reservation = Reservation::take(&self.code_budget, self.limits.code_timeout)
            .ok_or_else(|| {
                host_stop(BlockError::Terminal {
                    reason: "this call's Python time budget is spent".to_owned(),
                })
            })?;
        let deadline = self
            .deadline
            .min(reservation.started + reservation.reserved);
        let mounts = tokio::time::timeout_at(deadline, async {
            let writer = workspace.writer().await;
            self.blocking(move || writer.mounts()).await
        })
        .await
        .map_err(|_| {
            host_stop(BlockError::Terminal {
                reason: "Python exceeded its time limit".to_owned(),
            })
        })??
        .map_err(host_stop)?;
        let (value, output) = self
            .envelopes
            .time(
                Envelope::Sandbox,
                self.sandbox.exec(
                    self.caller.data_tenant_id,
                    source,
                    Vec::new(),
                    mounts,
                    deadline,
                    Some(&workspace),
                    bridge,
                    &self.envelopes,
                ),
            )
            .await
            .map_err(host_stop)?;
        let (repr, whole) = repr(&value, self.limits.tool_result_max_bytes);
        Ok(json!({"value": repr, "value_truncated": !whole, "output": output}))
    }

    /// The attempt's workspace.
    ///
    /// # Errors
    /// Returns [`ToolError::Invocation`] when the attempt has none, which
    /// [`HostedTools::open`] prevents for every tool that needs one.
    fn workspace(&self) -> Result<&Arc<Workspace>, ToolError> {
        self.workspace
            .as_ref()
            .ok_or_else(|| invocation("this call has no workspace".to_owned()))
    }
}

impl<W: ClaimRecording> PublicationHost<W> for Invocation<W> {
    type Error = ToolError;

    /// Retain `path` of the attempt's workspace; see [`Publications::path`].
    ///
    /// # Errors
    /// Returns [`Publications::path`]'s refusals, and
    /// [`ToolError::Invocation`] when the attempt has no workspace.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime, which the freeze and the background
    /// flush need.
    async fn publish_path(
        &self,
        run: &RunState<W>,
        call: &PublishCall,
        path: &str,
    ) -> Result<PublicationKind, ToolError> {
        Publications::new(&self.state, &self.caller, run, self.limits)
            .path(call, self.workspace()?, path, &self.work)
            .await
    }

    /// Retain `value`; see [`Publications::json`].
    ///
    /// # Errors
    /// Returns [`Publications::json`]'s refusals.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn publish_json(
        &self,
        run: &RunState<W>,
        call: &PublishCall,
        value: Value,
    ) -> Result<PublicationKind, ToolError> {
        Publications::new(&self.state, &self.caller, run, self.limits).json(call, value)
    }
}

/// The limitation `artifacts.open` reports for a `/work` file that matches no
/// exact Artifact original: nothing retains or cites it past the step.
const COPY_UNRETAINED: &str = "this workspace file matches no exact Artifact original, so its \
     units carry no references and nothing retains it once this step ends; open the original \
     Artifact file to cite it";

/// The limitation `artifacts.open` reports for an external file: it is held
/// only for the attempt that received it.
const EXTERNAL_UNRETAINED: &str = "an external file is held only while this step runs: it is no \
     Artifact original, so its units carry no references and a later step cannot open it";

/// Python time taken from an action's budget for one `code.run`.
struct Reservation {
    /// The action's remaining budget.
    budget: Arc<Mutex<Duration>>,
    /// Time taken out of it.
    reserved: Duration,
    /// When the reservation was taken.
    started: Instant,
}

impl Reservation {
    /// Take up to `most` from `budget`, or `None` when it is spent.
    fn take(budget: &Arc<Mutex<Duration>>, most: Duration) -> Option<Self> {
        let mut left = budget.lock().unwrap_or_else(PoisonError::into_inner);
        let reserved = left.min(most);
        if reserved.is_zero() {
            return None;
        }
        *left -= reserved;
        Some(Self {
            budget: Arc::clone(budget),
            reserved,
            started: Instant::now(),
        })
    }
}

impl Drop for Reservation {
    /// Return the unused part; elapsed time stays spent whether the call
    /// finished, failed, or was cancelled.
    fn drop(&mut self) {
        let unused = self.reserved.saturating_sub(self.started.elapsed());
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner) += unused;
    }
}

/// Text formatted up to `max` bytes; a write that would pass it keeps the
/// part that fits and fails, which stops the formatter's traversal there.
struct Capped {
    /// What fit.
    text: String,
    /// Byte limit.
    max: usize,
}

impl Capped {
    /// Empty text limited to `max` bytes.
    const fn new(max: usize) -> Self {
        Self {
            text: String::new(),
            max,
        }
    }
}

impl fmt::Write for Capped {
    /// Append `piece`, or the part of it that fits and fail.
    ///
    /// # Errors
    /// Returns [`fmt::Error`] once the limit is reached.
    fn write_str(&mut self, piece: &str) -> fmt::Result {
        let room = self.max - self.text.len();
        if piece.len() <= room {
            self.text.push_str(piece);
            return Ok(());
        }
        self.text
            .push_str(&piece[..piece.floor_char_boundary(room)]);
        Err(fmt::Error)
    }
}

/// Python's `repr` of `value`, cut at `max` bytes, and whether it is whole.
///
/// Formats through Monty's borrowed `Display` (and [`StringRepr`] for
/// strings, whose `Display` is `str`) into a [`Capped`] writer, so a large
/// value stops formatting at the limit instead of building its full repr.
fn repr(value: &MontyObject, max: usize) -> (String, bool) {
    let mut text = Capped::new(max);
    let whole = match value.as_ref().as_str() {
        Some(string) => write!(text, "{}", StringRepr(string)),
        None => write!(text, "{value}"),
    }
    .is_ok();
    (text.text, whole)
}

/// One declared built-in bound to an invocation.
struct Builtin<W: ClaimRecording> {
    /// The built-in.
    tool: BuiltinTool,
    /// What the model is told it does.
    description: String,
    /// Its closed argument schema.
    input_schema: Value,
    /// The invocation it runs in.
    invocation: Arc<Invocation<W>>,
}

#[async_trait]
impl<W: ClaimRecording> AgentTool for Builtin<W> {
    /// The wire name; the Agent executor renames it for providers.
    fn name(&self) -> &str {
        self.tool.as_str()
    }

    /// The tool description.
    fn description(&self) -> &str {
        &self.description
    }

    /// The closed argument schema.
    fn input_schema(&self) -> Value {
        self.input_schema.clone()
    }

    /// Any JSON object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Authorize, then run the tool outside any provider call; `publish`
    /// refuses, since it needs the call's identity.
    ///
    /// # Errors
    /// Returns [`Invocation::spawn`] failures.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        self.invocation
            .spawn(self.tool, None, args)
            .await
            .map(|output| output.value)
    }

    /// Authorize, then run the tool for provider tool call `call_id`,
    /// keeping only its JSON value.
    ///
    /// # Errors
    /// Returns [`Invocation::spawn`] failures.
    async fn invoke_call(&self, call_id: &str, args: Value) -> Result<Value, ToolError> {
        self.invocation
            .spawn(self.tool, Some(call_id), args)
            .await
            .map(|output| output.value)
    }

    /// Authorize, then run the tool for a model's provider call `call_id`,
    /// keeping the images `artifacts.open` returns.
    ///
    /// # Errors
    /// Returns [`Invocation::spawn`] failures.
    async fn invoke_content(&self, call_id: &str, args: Value) -> Result<ToolOutput, ToolError> {
        self.invocation.spawn(self.tool, Some(call_id), args).await
    }
}

/// One tool of a registered external MCP server bound to an invocation.
struct Remote<W: ClaimRecording> {
    /// Provider-safe qualified name, `<card>_<tool>`.
    name: String,
    /// What the server says the tool does.
    description: String,
    /// The server's argument schema.
    input_schema: Value,
    /// The server's result schema as bound for this attempt, `null` when
    /// it declares none.
    output_schema: Value,
    /// The exact Card UID and upstream tool each call is authorized as.
    id: ExternalTool,
    /// The pinned Card the call goes to.
    card: CardRef,
    /// The invocation it runs in.
    invocation: Arc<Invocation<W>>,
}

#[async_trait]
impl<W: ClaimRecording> AgentTool for Remote<W> {
    /// The provider-safe qualified name.
    fn name(&self) -> &str {
        &self.name
    }

    /// The server's description.
    fn description(&self) -> &str {
        &self.description
    }

    /// The server's argument schema.
    fn input_schema(&self) -> Value {
        self.input_schema.clone()
    }

    /// The server's result schema as bound, `null` when it declares none.
    fn output_schema(&self) -> Value {
        self.output_schema.clone()
    }

    /// Authorize, then call the server, keeping only the JSON value.
    ///
    /// # Errors
    /// Returns [`Invocation::remote`] failures.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        self.invocation
            .remote(&self.id, &self.card, args)
            .await
            .map(|output| output.value)
    }

    /// Authorize, then call the server for a model's provider call, keeping
    /// the images it returns.
    ///
    /// # Errors
    /// Returns [`Invocation::remote`] failures.
    async fn invoke_content(&self, _call_id: &str, args: Value) -> Result<ToolOutput, ToolError> {
        self.invocation.remote(&self.id, &self.card, args).await
    }
}

#[async_trait]
impl<W: ClaimRecording> CodeTool for Invocation<W> {
    /// Authorize, then run `code.run` with `bridge` serving its nested calls.
    ///
    /// # Errors
    /// Returns [`Invocation::call`] failures.
    async fn run(&self, args: Value, bridge: ToolBridge) -> Result<Value, ToolError> {
        self.call(BuiltinTool::CodeRun, None, args, Some(&bridge))
            .await
    }
}

/// Where an `artifacts.list_files` listing continues: the exact Artifact,
/// the prefix, and the last path returned.
#[derive(serde::Serialize, Deserialize)]
struct ListPosition {
    /// The listed Artifact's UID.
    uid: CardUid,
    /// The listing's path prefix.
    prefix: String,
    /// The last path the previous page returned.
    after: String,
}

/// The tool failure of evidence failure `error`: a refusal the model can
/// correct, or the host's own capacity or availability stop.
fn blocked(error: BlockError) -> ToolError {
    match error {
        BlockError::Terminal { reason } => refused("artifact_read", "source", reason),
        other => host_stop(other),
    }
}

/// Arguments of `bifrost.list_tables`: none.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

/// Arguments of `fs.list`, `fs.read`, and `fs.extract`; each reads only
/// its own fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FsArgs {
    /// Workspace path the tool lists, reads, or extracts.
    #[serde(default)]
    path: String,
    /// First piece `fs.read` returns.
    #[serde(default)]
    start: usize,
    /// The view `fs.read` shows.
    #[serde(default)]
    view: View,
    /// New `/work` file `fs.extract` writes.
    #[serde(default)]
    output_path: String,
}

/// Arguments of `code.run`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeArgs {
    /// Python whose last expression is the result.
    source: String,
}

/// Arguments of `fs.write`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    /// The `/work` file to create or replace.
    path: String,
    /// Its whole UTF-8 content.
    content: String,
}

/// Arguments of `publish`: a name and exactly one source, which
/// [`Invocation::publish`] checks.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    /// The logical name, `[A-Za-z0-9_-]{1,64}`.
    name: String,
    /// A `/work` file or directory to retain.
    #[serde(default)]
    path: Option<String>,
    /// A JSON value to retain; an explicit `null` is a value.
    #[serde(default, deserialize_with = "present")]
    value: Option<Value>,
}

/// A field that is present, so an explicit JSON `null` is `Some(Null)`
/// rather than absent.
///
/// # Errors
/// Never fails for JSON input: every JSON value deserializes.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// The description and argument schema of `tool`; Card, Bifrost, and
/// Experiment read tools reuse the MCP catalog's.
///
/// # Panics
/// Panics when the MCP catalog lacks a Card, Bifrost, or Experiment built-in, an
/// invariant the catalog's own tests hold.
fn descriptor(tool: BuiltinTool) -> (String, Value) {
    let path =
        json!({"type": "string", "description": "Absolute workspace path under /inputs or /work."});
    let view = json!({"type": "string", "enum": ["file", "evidence"], "default": "file", "description": "`file` shows the file's own lines; `evidence` the original evidence it holds, with references to cite."});
    let (description, schema) = match tool {
        BuiltinTool::FsList => (
            "List the files under a workspace directory with their sizes; each /inputs file \
             names the original input slots it came from in `sources`, and `evidence` says \
             whether fs.read and fs.search can show it in their evidence view.",
            json!({"type": "object", "properties": {"path": path}, "required": ["path"], "additionalProperties": false}),
        ),
        BuiltinTool::FsRead => (
            "Read a UTF-8 workspace file as its actual lines, each with a `lines` locator, \
             starting at piece `start`; follow `next` to continue, since long lines arrive in \
             pieces sharing one locator. Nothing is parsed: directories and binary files are \
             refused, so run fs.extract on a document first. Cite an /inputs file by one of its \
             `sources` slots with the line's locator. With `view: evidence` it instead returns the \
             original evidence the file holds: each unit's `text`, its original `source`, and a \
             `reference` to cite it by. That covers an /inputs file of one input (its lines, JSON \
             values, or the whole file for an image or archive) and an unchanged fs.extract \
             output (the original document's pages, slides, or values); other files are refused.",
            json!({"type": "object", "properties": {"path": path, "start": {"type": "integer", "minimum": 0}, "view": view}, "required": ["path"], "additionalProperties": false}),
        ),
        BuiltinTool::FsSearch => (
            "Search the UTF-8 lines of workspace files, returning one match per line with its \
             path, `lines` locator, snippet, and the original input slots (`sources`) of /inputs \
             files. `query` is literal text unless `regex` is true (Rust regex syntax); case is \
             ignored unless `case_sensitive`. `path` limits the search to one file or directory; \
             `glob` keeps files whose basename (no `/` in the pattern) or path relative to that \
             directory matches, `*` within one segment and `**` across them. Binary files are \
             skipped. With `view: evidence` it searches the original evidence fs.read's evidence \
             view shows, returning each match's `text`, original `source`, and a `reference` to \
             cite it by; `unavailable` counts the files skipped for having no evidence view.",
            json!({"type": "object", "properties": {
                "query": {"type": "string", "minLength": 1},
                "regex": {"type": "boolean", "default": false},
                "case_sensitive": {"type": "boolean", "default": false},
                "path": path,
                "glob": {"type": "string", "minLength": 1},
                "view": view
            }, "required": ["query"], "additionalProperties": false}),
        ),
        BuiltinTool::FsExtract => (
            "Extract a workspace document (PDF, DOCX, XLSX, PPTX, CSV, JSON, text, Markdown, or \
             HTML) with Wyrd's extractor and write the extraction JSON to a new file under /work. \
             Returns `output_path`, the document's `sources`, `extractor_version`, and whether \
             the output has an `evidence` view, its original document's passages, which lasts \
             until the output changes; read the output with fs.read. An existing output path is \
             refused.",
            json!({"type": "object", "properties": {
                "path": path,
                "output_path": {"type": "string", "description": "New file path under /work."}
            }, "required": ["path", "output_path"], "additionalProperties": false}),
        ),
        BuiltinTool::FsWrite => (
            "Create or replace one UTF-8 text file under /work, this call's private scratch, \
             creating missing parent directories. Returns the `path` and the `bytes` written. \
             /inputs is read-only, and writes count against the /work budget.",
            json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "File path under /work."},
                "content": {"type": "string", "description": "The file's whole UTF-8 content."}
            }, "required": ["path", "content"], "additionalProperties": false}),
        ),
        BuiltinTool::CodeRun => (
            "Run sandboxed Python that chains multiple selected JSON tools in one turn via \
             `await call_tool(name, arguments)` (with /inputs read-only and /work writable) to \
             filter, join, and compute before returning compact output. Returns printed output \
             and the repr of the last expression, both cut at the result limit; no network, host \
             files, or packages. Nested `call_tool` calls return JSON only (invoke media/image \
             tools directly via wyrd_tool), share this Agent's tool budget, and raise \
             RuntimeError carrying the JSON problem with its stable `code` on failure.",
            json!({"type": "object", "properties": {"source": {"type": "string"}}, "required": ["source"], "additionalProperties": false}),
        ),
        BuiltinTool::Publish => (
            "Retain content for the steps that read this step's publications, under a logical \
             `name` (letters, digits, `_`, `-`; at most 64). Give exactly one source: `path`, an \
             existing /work file or whole directory, snapshotted now so later writes do not \
             change it; or `value`, any JSON value, null included. Returns `{name, kind}` once \
             retained; calling it again under a name this attempt published is refused. A final \
             answer is not a publication.",
            json!({"type": "object", "properties": {
                "name": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,64}$"},
                "path": {"type": "string", "description": "A /work file or directory."},
                "value": {"description": "Any JSON value, null included."}
            }, "required": ["name"], "additionalProperties": false}),
        ),
        BuiltinTool::ArtifactsListFiles => (
            "List one page of an exact Artifact Card's stored files in path order without \
             reading them: each file's `path`, `size_bytes`, `sha256`, `format`, and the \
             `read_kinds` artifacts.open can select. `prefix` keeps paths starting with it; \
             `limit` defaults to 50 and is at most 200; pass `next_cursor` back as `cursor`, \
             with the same card and prefix, for the next page.",
            json!({"type": "object", "properties": {
                "card": card_ref(),
                "prefix": {"type": "string"},
                "cursor": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200}
            }, "required": ["card"], "additionalProperties": false}),
        ),
        BuiltinTool::ArtifactsDownload => (
            "Materialize one Artifact file into /work for script or code.run processing (not \
             needed just to inspect a file — call artifacts.open directly). Copies an exact \
             Artifact `card`, at its `path`, into `destination`, a new file path under /work, as \
             its verified original; an existing destination is refused, never replaced. The bytes \
             are checked against the stored size and digest before they appear, and count against \
             the /work budget. Returns the `/work` `path`, the exact `card` with its UID, \
             `artifact_path`, `size_bytes`, and `sha256`. artifacts.open on the returned path \
             reports this original while the file is unchanged.",
            json!({"type": "object", "properties": {
                "card": card_ref(),
                "path": {"type": "string", "description": "Card-relative file path artifacts.list_files reports."},
                "destination": {"type": "string", "description": "New file path under /work."}
            }, "required": ["card", "path", "destination"], "additionalProperties": false}),
        ),
        BuiltinTool::ArtifactsOpen => (
            "Open an Artifact file directly using its Card reference and path, or open a /work, \
             /inputs, or external file, to inspect its image pixels, table rows, or text without \
             downloading first. `source` is exactly one of \
             `artifact` (an exact Artifact `card` and file `path`), `workspace` (an /inputs \
             or /work `path`), or `external` (the `handle` of a file a registered server's \
             tool returned in this step, listed in that result's `files`). `selection` is the \
             string \"auto\", the default selection of the file's first read kind, or exactly \
             one of: `image` (PNG, JPEG, GIF, TIFF, PDF: optional one-based `page`, a GIF's \
             frame, a TIFF's image or a rendered PDF page, and pixel `crop` {x, y, width, \
             height}), whose \
             actual pixels you receive as an image; `table` (CSV or XLSX: optional XLSX \
             `sheet`, `columns` by header name and `limit` rows, default 50, at most 200; or \
             only the `cursor` a previous open returned); or `text` (one PDF `page` or PPTX \
             slide; or `start` unit and `limit` units, default 50, at most 200; or only a \
             returned `cursor`). Returns the source's `sha256`, `size_bytes`, `format`, its \
             exact Artifact `original` when the bytes are one, the `external` server, tool and \
             resource URI of an external source, the `selection` read, the \
             `content` (image dimensions, table `columns` and `rows` with one-based source \
             `row` numbers, the header being row 1, or text `units` with their locators), \
             `next_cursor`, and `limitations`, such as an image downscaled to fit the result \
             limit.",
            json!({"type": "object", "properties": {
                "source": {"type": "object", "properties": {
                    "artifact": {"type": "object", "properties": {
                        "card": card_ref(),
                        "path": {"type": "string"}
                    }, "required": ["card", "path"], "additionalProperties": false},
                    "workspace": {"type": "object", "properties": {"path": path}, "required": ["path"], "additionalProperties": false},
                    "external": {"type": "object", "properties": {
                        "handle": {"type": "string"}
                    }, "required": ["handle"], "additionalProperties": false}
                }, "minProperties": 1, "maxProperties": 1, "additionalProperties": false},
                "selection": {"anyOf": [
                    {"type": "string", "enum": ["auto"]},
                    {"type": "object", "properties": {
                        "image": {"type": "object", "properties": {
                            "page": {"type": "integer", "minimum": 1},
                            "crop": {"type": "object", "properties": {
                                "x": {"type": "integer", "minimum": 0},
                                "y": {"type": "integer", "minimum": 0},
                                "width": {"type": "integer", "minimum": 1},
                                "height": {"type": "integer", "minimum": 1}
                            }, "required": ["x", "y", "width", "height"], "additionalProperties": false}
                        }, "additionalProperties": false},
                        "table": {"type": "object", "properties": {
                            "sheet": {"type": "string"},
                            "columns": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                            "limit": {"type": "integer", "minimum": 1, "maximum": 200},
                            "cursor": {"type": "string"}
                        }, "additionalProperties": false},
                        "text": {"type": "object", "properties": {
                            "page": {"type": "integer", "minimum": 1},
                            "start": {"type": "integer", "minimum": 1},
                            "limit": {"type": "integer", "minimum": 1, "maximum": 200},
                            "cursor": {"type": "string"}
                        }, "additionalProperties": false}
                    }, "minProperties": 1, "maxProperties": 1, "additionalProperties": false}
                ]}
            }, "required": ["source", "selection"], "additionalProperties": false}),
        ),
        _ => {
            return wyrd_server_registry::mcp_tools::cards::descriptors()
                .into_iter()
                .chain(wyrd_server_analytics::mcp_tools::descriptors())
                .chain(wyrd_server_registry::mcp_tools::experiments::descriptors_unscoped())
                .find(|descriptor| descriptor.name == tool.as_str())
                .map(|descriptor| {
                    (
                        descriptor.description.unwrap_or_default().into_owned(),
                        Value::Object((*descriptor.input_schema).clone()),
                    )
                })
                .expect("every Card, Bifrost, and Experiment built-in has an MCP descriptor");
        }
    };
    (description.to_owned(), schema)
}

/// The argument schema of an exact Card reference.
fn card_ref() -> Value {
    json!({"type": "object", "properties": {
        "kind": {"type": "string"},
        "name": {"type": "string"},
        "version": {"type": "string"},
        "uid": {"type": "string"}
    }, "required": ["kind", "name", "version"], "additionalProperties": false})
}

/// Deserialize `args` into a tool's closed arguments.
///
/// # Errors
/// Returns [`ToolError::InvalidInput`] for unknown, missing, or mistyped
/// fields, including any attempt to pass authentication context.
fn parse<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|error| ToolError::InvalidInput(error.to_string()))
}

/// Serialize an owner's answer, keeping its error's stable problem.
///
/// # Errors
/// Returns the owner's error as [`tool_error`], or
/// [`ToolError::OutputSerialization`].
fn to_value<T: serde::Serialize>(result: Result<T, WyrdError>) -> Result<Value, ToolError> {
    serde_json::to_value(result.map_err(|error| tool_error(&error))?)
        .map_err(|error| ToolError::OutputSerialization(error.to_string()))
}

/// The tool failure of host failure `error`, kept as its typed cause so the
/// Agent session stops the invocation with it.
pub(super) fn host_stop(error: BlockError) -> ToolError {
    ToolError::Invocation {
        detail: error.to_string(),
        cause: Some(Box::new(error)),
    }
}

/// The shared tool output of one remote MCP `result`: its text, its
/// structured content, its images, and its embedded resources, all kept,
/// each image bounded as `artifacts.open` bounds one within a
/// `result_max_bytes` result and each resource handed to `admit` as its
/// URI, declared MIME type, and bytes.
///
/// Structured content alone is the value, as is text alone. A result with
/// both is `{"text", "structured"}`, unless a text block is only the
/// serialized copy of the structured content the protocol recommends for
/// older clients, which adds nothing and is not repeated. A result with
/// resources is that object with `files`, the admitted [`ExternalFile`]s,
/// and never carries their bytes. What bounding an image could not show,
/// such as a downscale, joins the text. Each bounded image's memory charge
/// moves to `delivered`, which holds it while the model keeps the image.
///
/// # Errors
/// Returns the server's own text when it reports a tool failure, a refusal
/// of content that is neither text, an image, nor an embedded resource, a
/// blob that is not base64, the image refusals of [`bound_images`], and
/// `admit`'s failure.
fn remote_output(
    result: rmcp::model::CallToolResult,
    result_max_bytes: usize,
    limits: wyrd_extract::ExtractLimits,
    memory: &wyrd_runtime::resources::ByteLedger,
    delivered: &Delivered,
    mut admit: impl FnMut(String, Option<String>, Vec<u8>) -> Result<ExternalFile, ToolError>,
) -> Result<ToolOutput, ToolError> {
    let mut text = String::new();
    let mut media = Vec::new();
    let mut files = Vec::new();
    for block in result.content {
        match block {
            rmcp::model::ContentBlock::Text(part) => {
                let copy = result
                    .structured_content
                    .as_ref()
                    .is_some_and(|structured| {
                        serde_json::from_str::<Value>(&part.text)
                            .is_ok_and(|value| value == *structured)
                    });
                if !copy || result.is_error == Some(true) {
                    text.push_str(&part.text);
                }
            }
            rmcp::model::ContentBlock::Image(image) => media.push(MediaRef {
                kind: MediaKind::Image,
                source: MediaSource::Base64 {
                    mime_type: image.mime_type,
                    data: image.data,
                },
            }),
            rmcp::model::ContentBlock::Resource(_) if result.is_error == Some(true) => {}
            rmcp::model::ContentBlock::Resource(embedded) => {
                let (uri, mime_type, bytes) = match embedded.resource {
                    rmcp::model::ResourceContents::TextResourceContents {
                        uri,
                        mime_type,
                        text,
                        ..
                    } => (uri, mime_type, text.into_bytes()),
                    rmcp::model::ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(blob)
                            .map_err(|error| {
                                invocation(format!(
                                    "the server's {uri} blob is not base64: {error}"
                                ))
                            })?;
                        (uri, mime_type, bytes)
                    }
                    _ => {
                        return Err(invocation(
                            "the server returned a resource that is neither text nor a blob"
                                .to_owned(),
                        ));
                    }
                };
                files.push(admit(uri, mime_type, bytes)?);
            }
            _ => {
                return Err(invocation(
                    "the server returned content that is neither text, an image, nor an \
                     embedded resource"
                        .to_owned(),
                ));
            }
        }
    }
    if result.is_error == Some(true) {
        return Err(invocation(text));
    }
    let (media, limitations) = bound_images(media, result_max_bytes, limits, memory, delivered)?;
    for limitation in limitations {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&limitation);
    }
    let value = match (result.structured_content, files.is_empty()) {
        (Some(structured), true) if text.is_empty() => structured,
        (None, true) => Value::String(text),
        (structured, _) => {
            let mut object = serde_json::Map::new();
            if !text.is_empty() || files.is_empty() {
                object.insert("text".to_owned(), Value::String(text));
            }
            if let Some(structured) = structured {
                object.insert("structured".to_owned(), structured);
            }
            if !files.is_empty() {
                let files = serde_json::to_value(files)
                    .map_err(|error| ToolError::OutputSerialization(error.to_string()))?;
                object.insert("files".to_owned(), files);
            }
            Value::Object(object)
        }
    };
    Ok(ToolOutput { value, media })
}

/// The files registered MCP servers returned to one Agent step attempt,
/// each under the opaque random handle its [`ExternalFile`] carries and
/// charged to process memory until the attempt's tools drop.
///
/// The map lives on the attempt's [`Invocation`], so a handle names
/// nothing in any other attempt, invocation, or tenant.
#[derive(Default)]
struct ExternalFiles {
    /// Admitted files by handle.
    files: Mutex<HashMap<String, Admitted>>,
}

/// One admitted external file.
struct Admitted {
    /// Its provenance and digest.
    file: ExternalFile,
    /// The format its declared MIME type or URI extension names.
    format: Option<MediaFormat>,
    /// The bytes and their charge stay together through the last reader.
    source: Arc<Loaded>,
}

/// One embedded resource a registered server's tool returned, with what
/// admitting it needs.
struct Resource<'a> {
    /// The process ledger the bytes are charged to.
    memory: &'a wyrd_runtime::resources::ByteLedger,
    /// The largest file admitted.
    file_max_bytes: u64,
    /// The exact pinned Mcp Card of the server.
    mcp: &'a CardRef,
    /// The server tool whose result carried the resource.
    tool: &'a str,
    /// The resource URI.
    uri: String,
    /// The declared MIME type.
    mime_type: Option<String>,
    /// The resource's bytes.
    bytes: Vec<u8>,
}

impl ExternalFiles {
    /// Admit `resource` under a fresh random handle and describe it.
    ///
    /// # Errors
    /// Returns a tool failure for a file over `file_max_bytes`, and a busy
    /// host stop, admitting nothing, when process memory cannot hold it.
    fn admit(&self, resource: Resource<'_>) -> Result<ExternalFile, ToolError> {
        let size_bytes = u64::try_from(resource.bytes.len()).unwrap_or(u64::MAX);
        if size_bytes > resource.file_max_bytes {
            return Err(invocation(format!(
                "the server's {} is {size_bytes} bytes, over the {}-byte file limit",
                resource.uri, resource.file_max_bytes
            )));
        }
        let charge = resource.memory.try_charge(size_bytes).map_err(|_| {
            host_stop(BlockError::Busy {
                reason: "process memory cannot hold the server's file now".to_owned(),
            })
        })?;
        let format = resource
            .mime_type
            .as_deref()
            .and_then(|mime| mime.parse::<MediaFormat>().ok())
            .or_else(|| super::evidence::extension_format(&resource.uri));
        let file = ExternalFile {
            handle: format!("ext-{}", uuid::Uuid::new_v4().simple()),
            mcp: resource.mcp.clone(),
            tool: resource.tool.to_owned(),
            sha256: Sha256Hex::digest(&resource.bytes),
            size_bytes,
            uri: resource.uri,
            mime_type: resource.mime_type,
        };
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                file.handle.clone(),
                Admitted {
                    file: file.clone(),
                    format,
                    source: Arc::new(Loaded {
                        bytes: resource.bytes,
                        charge,
                    }),
                },
            );
        Ok(file)
    }

    /// The admitted file `handle` names: its description, format, and
    /// bytes; `None` for a handle this attempt never admitted.
    fn get(&self, handle: &str) -> Option<(ExternalFile, Option<MediaFormat>, Arc<Loaded>)> {
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(handle)
            .map(|admitted| {
                (
                    admitted.file.clone(),
                    admitted.format,
                    Arc::clone(&admitted.source),
                )
            })
    }
}

/// A plain tool failure with `detail`.
pub(super) fn invocation(detail: String) -> ToolError {
    ToolError::Invocation {
        detail,
        cause: None,
    }
}

#[cfg(test)]
pub(super) mod pg_tests;

/// Python time is reserved before a call and settled when it ends.
#[cfg(test)]
mod tests {
    use super::*;

    /// Every selection the typed `artifacts.open` request accepts, `"auto"`
    /// included, is one its advertised schema accepts, so a model following
    /// the descriptor can ask for each supported read; mixed, unknown, and
    /// over-limit selections stay refused.
    ///
    /// # Panics
    /// Panics when the descriptor and the typed request disagree.
    #[test]
    fn open_descriptor_accepts_every_typed_selection() {
        let (_, schema) = descriptor(BuiltinTool::ArtifactsOpen);
        let validator = jsonschema::validator_for(&schema).expect("the descriptor is a schema");
        let card = json!({"kind": "Artifact", "name": "plots", "version": "1.0.0"});
        let supported = [
            json!("auto"),
            json!({"image": {}}),
            json!({"image": {"page": 2, "crop": {"x": 0, "y": 0, "width": 2, "height": 2}}}),
            json!({"table": {"sheet": "Holdout", "columns": ["auc"], "limit": 200}}),
            json!({"table": {"cursor": "abc"}}),
            json!({"text": {"page": 3}}),
            json!({"text": {"start": 2, "limit": 5}}),
            json!({"text": {"cursor": "abc"}}),
        ];
        for selection in supported {
            for source in [
                json!({"artifact": {"card": card, "path": "a.gif"}}),
                json!({"workspace": {"path": "/work/a.gif"}}),
                json!({"external": {"handle": "ext-0"}}),
            ] {
                let request = json!({"source": source, "selection": selection});
                serde_json::from_value::<OpenArtifactRequest>(request.clone())
                    .expect("the typed contract accepts it");
                assert!(
                    validator.is_valid(&request),
                    "advertised schema refuses {request}"
                );
            }
        }
        for refused in [
            json!("whole"),
            json!({"image": {}, "text": {}}),
            json!({"table": {"limit": 201}}),
            json!({"text": {"lines": 2}}),
        ] {
            let request =
                json!({"source": {"workspace": {"path": "/work/a"}}, "selection": refused});
            assert!(
                !validator.is_valid(&request),
                "advertised schema accepts {request}"
            );
        }
    }

    /// Concurrent reservations split the budget instead of each seeing all
    /// of it; dropping one returns only its unused time.
    ///
    /// # Panics
    /// Panics when reservations overbook the budget or refund spent time.
    #[tokio::test(start_paused = true)]
    async fn reservations_never_overbook_the_budget() {
        let budget = Arc::new(Mutex::new(Duration::from_secs(3)));
        let most = Duration::from_secs(2);
        let first = Reservation::take(&budget, most).expect("first");
        let second = Reservation::take(&budget, most).expect("second");
        assert_eq!(
            (first.reserved, second.reserved),
            (most, Duration::from_secs(1))
        );
        assert!(Reservation::take(&budget, most).is_none());
        tokio::time::advance(Duration::from_millis(1500)).await;
        drop(first);
        drop(second);
        assert_eq!(*budget.lock().expect("budget"), Duration::from_millis(500));
    }

    /// A remote result keeps everything it carries: text beside structured
    /// content stays with it, the protocol's serialized copy of the
    /// structured content is not repeated, images stay typed media, and a
    /// reported failure returns only the server's text.
    ///
    /// # Panics
    /// Panics when a supported part is dropped, duplicated or altered.
    #[test]
    fn remote_results_keep_text_beside_structured_content_and_images() {
        use rmcp::model::{CallToolResult, ContentBlock};

        /// A complete one-pixel PNG, inside every result limit.
        const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let convert = |result| {
            remote_output(
                result,
                HostedLimits::default().tool_result_max_bytes,
                HostedLimits::default().extract(),
                &wyrd_runtime::resources::ByteLedger::new(u64::MAX),
                &Delivered::default(),
                |_, _, _| unreachable!("these results carry no resource"),
            )
        };

        let cells = json!({"cells": [[1, 2]]});
        let mut mixed = CallToolResult::structured(cells.clone());
        mixed
            .content
            .push(ContentBlock::text("run 7 is provisional"));
        mixed.content.push(ContentBlock::image(PIXEL, "image/png"));
        let output = convert(mixed).expect("a mixed result converts");
        assert_eq!(
            output.value,
            json!({"text": "run 7 is provisional", "structured": cells})
        );
        assert_eq!(
            output.media,
            [MediaRef {
                kind: MediaKind::Image,
                source: MediaSource::Base64 {
                    mime_type: "image/png".to_owned(),
                    data: PIXEL.to_owned(),
                },
            }],
            "an image within the limit passes unchanged"
        );
        let truncated =
            CallToolResult::success(vec![ContentBlock::image("iVBORw0KGgo=", "image/png")]);
        assert!(
            convert(truncated).is_err(),
            "image bytes that do not read as their type are refused"
        );

        let plain = convert(CallToolResult::structured(cells.clone())).expect("converts");
        assert_eq!(plain.value, cells, "the serialized copy adds nothing");
        let text =
            convert(CallToolResult::success(vec![ContentBlock::text("42")])).expect("converts");
        assert_eq!(text.value, json!("42"), "text alone stays a string");
        let failed = convert(CallToolResult::error(vec![ContentBlock::text(
            "no such run",
        )]));
        assert!(
            matches!(&failed, Err(ToolError::Invocation { detail, .. }) if detail == "no such run"),
            "{failed:?}"
        );
    }

    /// An embedded resource a server returns is admitted under a random
    /// handle that only its own attempt's files resolve; the value lists its
    /// provenance and digest, never its bytes; the bytes stay charged while
    /// admitted; and a file process memory cannot hold is a busy stop that
    /// admits nothing.
    ///
    /// # Panics
    /// Panics when a handle resolves elsewhere, the bytes leak into the
    /// value, or the charge is not held and returned.
    #[test]
    fn remote_resources_are_admitted_under_attempt_scoped_handles() {
        use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};
        use wyrd_runtime::resources::ByteLedger;

        let csv = b"id,score\n1,0.91\n".to_vec();
        let blob = base64::engine::general_purpose::STANDARD.encode(&csv);
        let result = || {
            CallToolResult::success(vec![
                ContentBlock::text("one report"),
                ContentBlock::resource(ResourceContents::BlobResourceContents {
                    uri: "mlflow-artifacts:/run/report.csv".to_owned(),
                    mime_type: Some("text/csv".to_owned()),
                    blob: blob.clone(),
                    meta: None,
                }),
            ])
        };
        let mcp: CardRef =
            serde_json::from_value(json!({"kind": "Mcp", "name": "mlflow", "version": "1.0.0"}))
                .expect("an exact Mcp reference");
        let convert = |files: &ExternalFiles, memory: &ByteLedger| {
            remote_output(
                result(),
                HostedLimits::default().tool_result_max_bytes,
                HostedLimits::default().extract(),
                memory,
                &Delivered::default(),
                |uri, mime_type, bytes| {
                    files.admit(Resource {
                        memory,
                        file_max_bytes: 1024,
                        mcp: &mcp,
                        tool: "get_artifact",
                        uri,
                        mime_type,
                        bytes,
                    })
                },
            )
        };

        let (mine, other) = (ExternalFiles::default(), ExternalFiles::default());
        let memory = ByteLedger::new(1024);
        let output = convert(&mine, &memory).expect("a resource result converts");
        let [file]: [ExternalFile; 1] =
            serde_json::from_value(output.value["files"].clone()).expect("files");
        assert_eq!(output.value["text"], "one report");
        assert!(
            !output.value.to_string().contains(&blob),
            "no bytes in the value"
        );
        assert_eq!(
            (file.sha256, file.size_bytes, file.tool.as_str()),
            (Sha256Hex::digest(&csv), csv.len() as u64, "get_artifact")
        );
        let (_, format, loaded) = mine.get(&file.handle).expect("its own attempt resolves it");
        assert_eq!(
            (format, loaded.bytes.as_slice()),
            (Some(MediaFormat::Csv), csv.as_slice())
        );
        assert!(
            other.get(&file.handle).is_none(),
            "another attempt resolves nothing"
        );
        assert_eq!(
            memory.used(),
            csv.len() as u64,
            "admitted bytes stay charged"
        );
        drop(mine);
        assert_eq!(
            memory.used(),
            csv.len() as u64,
            "in-flight reader holds the charge"
        );
        drop(loaded);
        assert_eq!(memory.used(), 0, "the last reader returns the charge");

        let cramped = ByteLedger::new(4);
        let refused = convert(&other, &cramped);
        assert!(
            matches!(&refused, Err(ToolError::Invocation { cause: Some(cause), .. })
                if matches!(cause.downcast_ref(), Some(BlockError::Busy { .. }))),
            "{refused:?}"
        );
        assert!(
            other.files.lock().expect("lock").is_empty(),
            "nothing admitted"
        );
    }

    /// Reprs keep Python's quoting and stop at the limit on a character
    /// boundary, for strings and containers alike.
    ///
    /// # Panics
    /// Panics when a repr changes or overflows the limit.
    #[test]
    fn reprs_stop_at_the_limit() {
        assert_eq!(
            repr(&MontyObject::string("it's"), 64),
            ("\"it's\"".to_owned(), true)
        );
        let big = MontyObject::list((0..100_000).map(|_| MontyObject::string("é\n")));
        let (text, whole) = repr(&big, 64);
        assert!(!whole);
        assert!(text.len() <= 64 && text.starts_with("['é\\n', "), "{text}");
        let (text, whole) = repr(&MontyObject::string("é".repeat(100)), 7);
        assert_eq!((text.as_str(), whole), ("'ééé", false));
    }
}
