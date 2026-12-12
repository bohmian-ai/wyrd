//! The tool seam an Agent step action or check uses.
//!
//! The host binds executable built-ins to one attempt's authority, deadline,
//! and workspace and hands them over as a [`ToolSession`]: a Skald
//! [`ToolRegistry`] holding only the tools the Agent declared, the optional
//! [`CodeTool`] that runs `code.run` with a [`ToolBridge`], and a guard that
//! releases the attempt's resources when dropped. The Agent executor resolves
//! each declared name through the registry into one selected catalog and
//! attaches only three fixed controls to the ordinary Skald Agent loop:
//! `wyrd_search_tools` and `wyrd_describe_tool` answer from that catalog,
//! and `wyrd_tool` invokes one selected tool by ID. An empty selection
//! attaches none.
//!
//! Control requests from the model and nested `call_tool` requests from
//! `code.run` share one path: each request first spends one unit of the
//! logical invocation's [`ToolCalls`] allowance, then its arguments are
//! bounded, every operation except `code.run` holds one of the session's
//! concurrency permits, and the admitted call is recorded in start order
//! with the recipient its result goes to. A request past the allowance, or a
//! host failure (a [`BlockError`] cause, such as a capacity refusal or a
//! `code.run` time limit or program failure, or an Oracle queue refusal),
//! halts the session: the Agent executor wakes and ends the invocation at
//! once, dropping calls still in flight, and the session's `before_model`
//! hook ends the loop before the model sees the stop. Nothing here is shared between invocations except
//! the engine-owned [`ToolCallsOwner`] of one step's attempts.

use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_agent::{BeforeModelFn, CallbackOutcome};
use skald_tool::discovery::{Catalog, Entry, Search};
use skald_tool::{AgentTool, StructuredInvocationError, ToolError, ToolOutput, ToolRegistry};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::{BuiltinTool, ExternalTool, McpSelection, ToolId};
use wyrd_spec::discovery::{
    Authorization, DescribeToolRequest, Effect, InvokeToolRequest, MAX_DESCRIBE_TOOLS,
    SearchToolsRequest, SearchToolsResponse, ToolDefinition, ToolDefinitionsResponse, ToolSummary,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::reference::CardRef;
use wyrd_spec::schema::schema_for;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{Citation, Producer, ToolCallRecord, ToolRecipient};

use super::{BlockError, CallInput};

/// Binds declared built-ins to one Agent step invocation.
///
/// The server implementation authorizes, materializes the workspace, and
/// builds tools carrying the invocation's original-subject authority. An
/// offline host without built-ins has no toolset, so an Agent declaring
/// tools fails rather than running without them.
#[async_trait]
pub trait AgentToolset: Send + Sync {
    /// Open the tool session for `tools` and the registered servers
    /// `sources` select of the Agent call `id`, in its resolved `workspace`
    /// and cancelled at `deadline`. `producer` is the step attempt a
    /// `publish` call retains content for; a check has none.
    ///
    /// Called once per Agent step or check attempt, before the first model
    /// call. The returned session lives exactly as long as that attempt.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when a tool needs a workspace the call
    /// does not declare or the workspace cannot be materialized within its
    /// limits or a source cannot be bound, [`BlockError::Retryable`] for a
    /// transient evidence read, and
    /// [`BlockError::Busy`] when the process has no workspace to admit.
    async fn open(
        &self,
        id: &TaskId,
        workspace: &BTreeMap<String, CallInput>,
        deadline: Instant,
        tools: &[BuiltinTool],
        sources: &[McpSelection],
        producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError>;
}

/// Bounds every call of one tool session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolLimits {
    /// Largest compact JSON result delivered to a recipient, in bytes.
    pub max_result_bytes: usize,
    /// Largest compact JSON argument object of one call, in bytes.
    pub max_argument_bytes: usize,
    /// Most direct and nested requests of one logical invocation.
    pub max_calls: u32,
}

/// Runs `code.run` with nested tool calls.
///
/// The host implements it for its sandbox; the session hands each run a
/// [`ToolBridge`] through which the program's `call_tool` requests take the
/// same path as the model's direct calls.
#[async_trait]
pub trait CodeTool: Send + Sync {
    /// Run the `code.run` arguments `args`, sending nested requests to
    /// `bridge`.
    ///
    /// # Errors
    /// Returns the tool failure the model sees; a failure whose cause is a
    /// [`BlockError`] halts the session with that error instead, so a time
    /// limit or a program failure ends the invocation.
    async fn run(&self, args: Value, bridge: ToolBridge) -> Result<Value, ToolError>;
}

/// The caller-owned tool-call records, request allowance, and host-work
/// settlement of one logical invocation: a step action across its retries,
/// or one check.
///
/// The engine creates one per invocation, keeps it outside every attempt it
/// times, and hands each attempt only a [`ToolCalls`] handle in
/// [`BlockCall::tool_calls`](super::BlockCall). After each attempt, even one
/// it timed out and dropped, it awaits [`Self::settle`] so host work the
/// attempt started ends before a retry or result, then reads
/// [`Self::settled`] into the produced result whatever the outcome. It is the
/// only way to await or read that state, so an executor cannot take the
/// cleanup its caller must finish.
///
/// When the owner itself is dropped before settling, as when its run
/// discards a speculative step or reaches its deadline, the host work still
/// owed moves to the [`HostWork`] it was [adopted by](Self::adopted_by), so
/// the run's owner can settle it before it records what follows.
#[derive(Debug)]
pub struct ToolCallsOwner {
    /// The state its handles share.
    calls: ToolCalls,
    /// Where settlements still owed go when the owner is dropped; `None`
    /// drops them with it.
    orphans: Option<HostWork>,
}

impl Default for ToolCallsOwner {
    /// A fresh invocation: no records, nothing spent, nothing to settle.
    fn default() -> Self {
        Self {
            calls: ToolCalls {
                inner: Arc::default(),
            },
            orphans: None,
        }
    }
}

impl Drop for ToolCallsOwner {
    /// Hands every settlement whose host work has not ended, including one
    /// a dropped [`Self::settle`] was awaiting, to the adopting
    /// [`HostWork`].
    fn drop(&mut self) {
        if let Some(orphans) = &self.orphans {
            let owed = std::mem::take(&mut *self.calls.inner.settlements());
            orphans.pending().extend(owed);
        }
    }
}

/// Host work that outlived the invocation that started it.
///
/// One run owns one, shared by its clones: every [`ToolCallsOwner`] the run
/// creates is [adopted](ToolCallsOwner::adopted_by) by it, so an invocation
/// dropped mid-attempt still leaves its started work owed here.
/// [`Self::settle`] waits for that work, which the run awaits before it
/// records a discarded step's disposition or its own deadline result.
#[derive(Clone, Default)]
pub struct HostWork {
    /// Settlements of dropped invocations whose host work has not ended.
    pending: Arc<Mutex<Vec<Owed>>>,
}

impl fmt::Debug for HostWork {
    /// The number of settlements owed, never their futures.
    ///
    /// # Errors
    /// Returns the formatter's error when writing to it fails.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostWork")
            .field("pending", &self.pending().len())
            .finish()
    }
}

impl HostWork {
    /// Locks the owed settlements; a poisoned lock is recovered, because
    /// every holder only adds or removes whole settlements under it.
    fn pending(&self) -> std::sync::MutexGuard<'_, Vec<Owed>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leave `settlement`, which resolves once some started host work has
    /// ended, for the next [`Self::settle`].
    pub fn adopt(&self, settlement: impl Future<Output = ()> + Send + 'static) {
        self.pending().push(Owed::new(Box::pin(settlement)));
    }

    /// Wait until the host work of every invocation dropped so far, and of
    /// any dropped while waiting, has ended.
    pub async fn settle(&self) {
        drain(&self.pending).await;
    }
}

/// One settlement owed until its host work ends.
///
/// It stays in its list while awaited and leaves only once it resolved, so
/// a waiter that is dropped mid-await leaves it owed, and to whichever
/// owner the list moves to, rather than taking it away. Its future sits
/// behind an async lock: one waiter polls it at a time, a waiter dropped
/// mid-await releases it for the next, and every other waiter waits for
/// the same end instead of finding the list empty.
#[derive(Clone)]
struct Owed(
    /// The settlement, `None` once it resolved; shared by every list and
    /// waiter holding this entry.
    Arc<tokio::sync::Mutex<Option<Settlement>>>,
);

impl Owed {
    /// Owes `settlement` until it resolves.
    fn new(settlement: Settlement) -> Self {
        Self(Arc::new(tokio::sync::Mutex::new(Some(settlement))))
    }

    /// Waits until the settlement resolved, polling it unless another
    /// waiter already is or it already resolved.
    ///
    /// # Cancellation
    /// Dropping the wait leaves the settlement unresolved and owed, for the
    /// next waiter to continue.
    async fn settle(&self) {
        let mut settlement = self.0.lock().await;
        if let Some(pending) = settlement.as_mut() {
            pending.await;
            *settlement = None;
        }
    }
}

/// Await each settlement in `pending`, including ones added while waiting,
/// removing each only once it resolved and never holding the list's lock
/// across an await.
///
/// # Cancellation
/// Dropping the wait removes nothing still unresolved, so `pending`, and
/// any owner it is handed to, still owes the work.
async fn drain(pending: &Mutex<Vec<Owed>>) {
    loop {
        let next = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned();
        let Some(owed) = next else {
            return;
        };
        owed.settle().await;
        pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|other| !Arc::ptr_eq(&other.0, &owed.0));
    }
}

impl ToolCallsOwner {
    /// The invocation as earlier runs of its execution left it, having
    /// spent `spent` requests.
    #[must_use]
    pub fn resumed(spent: u32) -> Self {
        let owner = Self::default();
        owner.calls.inner.spent.store(spent, Ordering::SeqCst);
        owner
    }

    /// Leave host work still owed when this owner is dropped to `work`.
    #[must_use]
    pub fn adopted_by(mut self, work: &HostWork) -> Self {
        self.orphans = Some(work.clone());
        self
    }

    /// Report the invocation's spent count to `recorder` after each request
    /// spends one, replacing any earlier recorder, so each attempt reports
    /// under its own record.
    pub(crate) fn record_with(&self, recorder: Recorder) {
        *self
            .calls
            .inner
            .recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(recorder);
    }

    /// Requests the invocation has spent so far, restored spend included.
    #[must_use]
    pub fn spent(&self) -> u32 {
        self.calls.inner.spent.load(Ordering::SeqCst)
    }

    /// A handle an attempt records into, spends from, and registers its host
    /// work with; it cannot await or read that state.
    #[must_use]
    pub fn handle(&self) -> ToolCalls {
        self.calls.clone()
    }

    /// Every admitted call in start order.
    ///
    /// A call still in flight when its attempt ended keeps its arguments and
    /// recipient but returned nothing, so it has no digest, zero bytes, and a
    /// cancellation error.
    #[must_use]
    pub fn settled(&self) -> Vec<ToolCallRecord> {
        self.calls
            .lock()
            .iter()
            .map(|(record, finished)| {
                let mut record = record.clone();
                if !finished {
                    record.output_sha256 = None;
                    record.returned_bytes = 0;
                    record.error =
                        Some("cancelled: the invocation ended before the call returned".to_owned());
                }
                record
            })
            .collect()
    }

    /// Wait until the host work every attempt's session started has ended.
    ///
    /// A session registers its settlement when it opens, so this still
    /// waits after the attempt that owned the session was dropped, as when
    /// the engine timed it out.
    pub async fn settle(&self) {
        drain(&self.calls.inner.settlements).await;
    }
}

/// An attempt's handle on its invocation's [`ToolCallsOwner`].
///
/// Tool calls spend its allowance and record into it, and a session
/// registers its host-work settlement with it; only the owner awaits that
/// settlement or reads the records. A clone shares the same state.
#[derive(Clone)]
pub struct ToolCalls {
    /// Shared state.
    inner: Arc<CallLog>,
}

/// The state behind [`ToolCallsOwner`] and its [`ToolCalls`] handles.
#[derive(Default)]
struct CallLog {
    /// Requests spent; never refunded.
    spent: AtomicU32,
    /// Where each new spent count is reported.
    recorder: Mutex<Option<Recorder>>,
    /// Admitted calls in start order, each with whether it finished.
    records: Mutex<Vec<(ToolCallRecord, bool)>>,
    /// Settlements of attempts' sessions whose host work has not ended.
    settlements: Mutex<Vec<Owed>>,
}

/// Receives an invocation's spent tool-request count after each request.
pub(crate) type Recorder = Arc<dyn Fn(u32) + Send + Sync>;

/// Resolves once the host work one session's calls started has ended.
type Settlement = Pin<Box<dyn Future<Output = ()> + Send>>;

impl fmt::Debug for ToolCalls {
    /// The spent count and record count, never arguments.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCalls")
            .field("spent", &self.inner.spent.load(Ordering::SeqCst))
            .field("records", &self.lock().len())
            .finish()
    }
}

impl CallLog {
    /// Locks the settlements still owed; a poisoned lock is recovered,
    /// because every holder only adds or removes whole settlements under it.
    fn settlements(&self) -> std::sync::MutexGuard<'_, Vec<Owed>> {
        self.settlements
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ToolCalls {
    /// Keep `settlement` for the owner's next [`ToolCallsOwner::settle`].
    fn defer(&self, settlement: Settlement) {
        self.inner.settlements().push(Owed::new(settlement));
    }

    /// Spend one request of `limit` and report the new count to the
    /// recorder, or return `false` once all are spent.
    pub(super) fn spend(&self, limit: u32) -> bool {
        let Ok(before) = self
            .inner
            .spent
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |spent| {
                (spent < limit).then(|| spent + 1)
            })
        else {
            return false;
        };
        let recorder = self
            .inner
            .recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(recorder) = recorder {
            recorder(before + 1);
        }
        true
    }

    /// Record an admitted call's start, returning its slot.
    fn start(&self, record: ToolCallRecord) -> usize {
        let mut records = self.lock();
        records.push((record, false));
        records.len() - 1
    }

    /// Replace the call at `slot` with its finished `record`.
    ///
    /// # Panics
    /// Panics when `slot` was not returned by [`Self::start`] on these
    /// records, which only ever grow.
    fn finish(&self, slot: usize, record: ToolCallRecord) {
        self.lock()[slot] = (record, true);
    }

    /// The records, surviving a poisoned lock.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(ToolCallRecord, bool)>> {
        self.inner
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The evidence references one Agent attempt's tools issued, each naming
/// the canonical original-source citation of a passage a tool returned.
///
/// A check whose Verdict cites by reference names these IDs; the Agent
/// executor resolves them before the session drops. IDs carry a random
/// per-attempt scope, so another attempt's, check's, or tenant's ID never
/// resolves here, and a retried attempt starts with none. Clones share one
/// collection.
#[derive(Clone)]
pub struct EvidenceReferences {
    /// The random prefix of every ID this attempt issues.
    scope: Arc<str>,
    /// Issued citations; an ID's suffix is its index.
    // ponytail: unbounded beyond the tool call and result limits that bound
    // how many passages an attempt can be shown; cap it if those grow.
    issued: Arc<Mutex<Vec<Citation>>>,
}

impl Default for EvidenceReferences {
    fn default() -> Self {
        Self::new()
    }
}

impl EvidenceReferences {
    /// An empty collection with a fresh random scope.
    #[must_use]
    pub fn new() -> Self {
        // A UUIDv7 leads with its timestamp; the scope takes its random tail.
        let scope = uuid::Uuid::now_v7().simple().to_string();
        Self {
            scope: Arc::from(&scope[20..]),
            issued: Arc::default(),
        }
    }

    /// Offer the next ID for `citation` to `emit`, which returns whether it
    /// showed the passage; only a shown passage's ID is issued, so every
    /// issued ID was returned to the model.
    pub fn issue_with(&self, citation: &Citation, emit: impl FnOnce(&str) -> bool) -> bool {
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        let id = format!("ref-{}-{}", self.scope, issued.len() + 1);
        let shown = emit(&id);
        if shown {
            issued.push(citation.clone());
        }
        shown
    }

    /// The citation `reference` names, when this attempt issued it.
    #[must_use]
    pub fn resolve(&self, reference: &str) -> Option<Citation> {
        let index: usize = reference
            .strip_prefix("ref-")?
            .strip_prefix(&*self.scope)?
            .strip_prefix('-')?
            .parse()
            .ok()?;
        let issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        issued.get(index.checked_sub(1)?).cloned()
    }
}

/// One external MCP tool a host bound to an attempt.
pub struct ExternalBinding {
    /// The identity its `tool:invoke` decision and record name.
    pub tool: ExternalTool,
    /// The exact `Mcp` Card the invocation pinned, with its UID.
    pub card: CardRef,
    /// The executable tool, catalogued as `<Mcp Card name>.<upstream tool>`.
    pub inner: Arc<dyn AgentTool>,
}

/// The tools of one attempt and the resources they hold.
pub struct ToolSession {
    /// External MCP tools, offered after the built-ins.
    external: Vec<ExternalBinding>,
    /// Executable tools keyed by built-in wire name.
    registry: ToolRegistry,
    /// What runs `code.run` with a bridge; without one `code.run` runs as
    /// its registry tool, computation only.
    code: Option<Arc<dyn CodeTool>>,
    /// Bounds of every call.
    limits: ToolLimits,
    /// Released when the session drops, such as the attempt workspace.
    _guard: Box<dyn Any + Send + Sync>,
    /// Resolves once host work the session's calls started has ended; it
    /// moves to the invocation's [`ToolCalls`] when the session opens. In a
    /// mutex only so the session is `Sync`.
    settled: Mutex<Option<Settlement>>,
    /// Raised by the first request that stops the session.
    halt: Halt,
    /// The evidence references the session's tools issue, when they issue
    /// any.
    references: Option<EvidenceReferences>,
}

impl ToolSession {
    /// A session over `registry` bounded by `limits`, holding `guard` until
    /// it drops.
    #[must_use]
    pub fn new(
        registry: ToolRegistry,
        limits: ToolLimits,
        guard: Box<dyn Any + Send + Sync>,
    ) -> Self {
        Self {
            external: Vec::new(),
            registry,
            code: None,
            limits,
            _guard: guard,
            settled: Mutex::new(None),
            halt: Halt::default(),
            references: None,
        }
    }

    /// Offer `external`, the registered servers' tools bound to this
    /// attempt, beside the built-ins.
    #[must_use]
    pub fn with_external(mut self, external: Vec<ExternalBinding>) -> Self {
        self.external = external;
        self
    }

    /// Resolve a check's cited references against `references`, which the
    /// session's evidence tools issue into.
    #[must_use]
    pub fn with_references(mut self, references: EvidenceReferences) -> Self {
        self.references = Some(references);
        self
    }

    /// The references the session's tools issued, when they issue any.
    pub(crate) const fn references(&self) -> Option<&EvidenceReferences> {
        self.references.as_ref()
    }

    /// Wait for `settled` before the attempt ends, so blocking host work a
    /// dropped call started, such as an extraction, ends before the
    /// attempt's resources are released and before the engine retries the
    /// step or produces its result, even when it timed the attempt out.
    #[must_use]
    pub fn with_settlement(mut self, settled: impl Future<Output = ()> + Send + 'static) -> Self {
        self.settled = Mutex::new(Some(Box::pin(settled)));
        self
    }

    /// Register the session's settlement with `calls`, whose owner awaits
    /// it after the attempt however it ended.
    pub fn register_with(&self, calls: &ToolCalls) {
        let settled = self
            .settled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(settled) = settled {
            calls.defer(settled);
        }
    }

    /// Run `code.run` through `code`, which receives a [`ToolBridge`].
    #[must_use]
    pub fn with_code(mut self, code: Arc<dyn CodeTool>) -> Self {
        self.code = Some(code);
        self
    }

    /// Why the session stopped, if a request stopped it.
    ///
    /// The Agent executor reads it once the loop ends: a raised halt decides
    /// the invocation's error whatever the loop returned: the host's
    /// [`BlockError`], such as [`BlockError::Busy`] for a capacity refusal,
    /// or a terminal `WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED` for a
    /// spent allowance.
    pub(crate) fn halted(&self) -> Option<BlockError> {
        self.halt.stop.borrow().as_ref().map(Stop::error)
    }

    /// Resolves once a request stops this session, immediately when one
    /// already did.
    ///
    /// The Agent executor races the loop against it, so a stop ends the
    /// invocation while sibling tool calls are still pending; dropping the
    /// loop drops those calls.
    pub(crate) async fn halt_raised(&self) {
        self.halt.raised().await;
    }

    /// A `before_model` hook that aborts the Agent loop once the session
    /// stopped, so the stop never reaches the model and no further model
    /// call is made.
    pub(crate) fn halt_before_model(&self) -> BeforeModelFn {
        let halt = self.halt.clone();
        Arc::new(move |_, _| match halt.stop.borrow().as_ref() {
            Some(stop) => CallbackOutcome::Abort(WyrdError::internal(format!(
                "the tool session stopped: {}",
                stop.error()
            ))),
            None => CallbackOutcome::Continue,
        })
    }

    /// Resolve every declared built-in and bound external tool into the
    /// attempt's selected catalog and return the three controls the model
    /// reaches it through: `wyrd.search_tools`, `wyrd.describe_tool`, and
    /// `wyrd.tool`, under their provider-safe names. A session selecting no
    /// tool returns none.
    ///
    /// Resolution goes through the Skald [`ToolRegistry`]. The controls and
    /// any [`ToolBridge`] share `calls` and at most `concurrency` active
    /// operations other than `code.run`, which holds no permit so its nested
    /// calls can always acquire one. The controls' names, descriptions, and
    /// schemas are fixed: selecting more tools grows the searchable catalog,
    /// never the model's initial tool definitions.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when the registry lacks a declared
    /// tool, so a tool is never silently omitted, or two tools share one
    /// catalog ID.
    pub fn resolve(
        &self,
        tools: &[BuiltinTool],
        calls: &ToolCalls,
        concurrency: usize,
    ) -> Result<Vec<Arc<dyn AgentTool>>, BlockError> {
        let mut declared = tools
            .iter()
            .map(|&tool| {
                self.registry
                    .resolve(tool.as_str())
                    .map(|inner| Declared {
                        id: tool.into(),
                        card: None,
                        name: tool.as_str().to_owned(),
                        inner,
                    })
                    .map_err(|error| BlockError::Terminal {
                        reason: format!("tool {}: {error}", tool.as_str()),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        declared.extend(self.external.iter().map(|bound| Declared {
            id: bound.tool.clone().into(),
            card: Some(bound.card.clone()),
            name: format!("{}.{}", bound.card.name, bound.tool.tool),
            inner: Arc::clone(&bound.inner),
        }));
        if declared.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = Catalog::new(declared.iter().enumerate().map(|(at, tool)| {
            let source = tool
                .card
                .as_ref()
                .map_or_else(|| WYRD_SOURCE.to_owned(), |card| card.name.to_string());
            let effect = match &tool.id {
                ToolId::Builtin(
                    BuiltinTool::FsWrite | BuiltinTool::Publish | BuiltinTool::CodeRun,
                )
                | ToolId::External(_) => Effect::Write,
                ToolId::Builtin(_) => Effect::Read,
            };
            let description = tool.inner.description();
            let entry = Entry {
                id: tool.name.clone(),
                summary: summary(description).to_owned(),
                group: source,
                effect,
                input_schema: tool.inner.input_schema(),
            };
            (entry, at)
        }))
        .map_err(|id| BlockError::Terminal {
            reason: format!("two selected tools are both named {id}"),
        })?;
        let dispatch = Arc::new(Dispatch {
            declared,
            code: self.code.clone(),
            limits: self.limits,
            calls: calls.clone(),
            halt: self.halt.clone(),
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
        });
        let selected = Arc::new(Selected { dispatch, catalog });
        Ok([Control::Search, Control::Describe, Control::Invoke]
            .into_iter()
            .map(|control| {
                Arc::new(ControlTool {
                    control,
                    selected: Arc::clone(&selected),
                }) as Arc<dyn AgentTool>
            })
            .collect())
    }
}

/// The source of every built-in in the selected catalog.
const WYRD_SOURCE: &str = "wyrd";

/// The first sentence of `description`, which search returns as a summary.
fn summary(description: &str) -> &str {
    let line = description.lines().next().unwrap_or_default().trim();
    line.find(". ").map_or(line, |end| &line[..=end])
}

/// Losslessly compact a JSON Schema for LLM tool descriptions while preserving
/// every validation keyword (`type`, `properties`, `required`, `enum`, `const`,
/// `format`, `pattern`, numeric/length bounds, `additionalProperties`, `$ref`,
/// `$defs`).
///
/// Specifically:
/// - strips non-validating metadata (`$schema`, `title`, `x-wyrd-serialized`)
/// - collapses `oneOf`/`anyOf` lists of pure string `const` variants into a
///   single `{"type": "string", "enum": [...]}`
/// - shortens multi-paragraph `description` prose to its first sentence
fn compact_schema_for_llm(value: Value) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    map.remove("$schema");
    map.remove("title");
    map.remove("x-wyrd-serialized");

    if let Some(Value::String(desc)) = map.get("description") {
        let short = summary(desc).to_owned();
        if short.is_empty() {
            map.remove("description");
        } else {
            map.insert("description".to_owned(), Value::String(short));
        }
    }

    for branch_key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(branches)) = map.get(branch_key)
            && !branches.is_empty()
            && let Some(values) = pure_string_const_enum(branches)
        {
            map.remove(branch_key);
            map.insert("type".to_owned(), Value::String("string".to_owned()));
            map.insert("enum".to_owned(), Value::Array(values));
        }
    }

    // Recurse into schema-valued maps (`properties`, `$defs`, `definitions`, `patternProperties`)
    // without touching their property/def keys (e.g. a field literally named `title`).
    for map_key in ["properties", "$defs", "definitions", "patternProperties"] {
        if let Some(Value::Object(entries)) = map.remove(map_key) {
            let compacted = entries
                .into_iter()
                .map(|(k, v)| (k, compact_schema_for_llm(v)))
                .collect();
            map.insert(map_key.to_owned(), Value::Object(compacted));
        }
    }

    // Recurse into schema-valued arrays (`oneOf`, `anyOf`, `allOf`, `prefixItems`).
    for arr_key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(Value::Array(items)) = map.remove(arr_key) {
            let compacted = items.into_iter().map(compact_schema_for_llm).collect();
            map.insert(arr_key.to_owned(), Value::Array(compacted));
        }
    }

    // Recurse into single subschema fields (`items`, `additionalProperties`, `not`, `if`, `then`, `else`).
    for sub_key in ["items", "additionalProperties", "not", "if", "then", "else"] {
        if let Some(sub) = map.remove(sub_key) {
            let compacted = if sub.is_object() {
                compact_schema_for_llm(sub)
            } else {
                sub
            };
            map.insert(sub_key.to_owned(), compacted);
        }
    }

    Value::Object(map)
}

/// If every branch in `branches` is a pure string `const` schema object, return
/// the ordered list of string values so the union collapses to `"enum"`.
fn pure_string_const_enum(branches: &[Value]) -> Option<Vec<Value>> {
    let mut values = Vec::with_capacity(branches.len());
    for branch in branches {
        let obj = branch.as_object()?;
        let Value::String(literal) = obj.get("const")? else {
            return None;
        };
        let allowed_keys = obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "const" | "type" | "description" | "title" | "$schema"
            )
        });
        if !allowed_keys {
            return None;
        }
        if let Some(ty) = obj.get("type")
            && ty.as_str() != Some("string")
        {
            return None;
        }
        values.push(Value::String(literal.clone()));
    }
    Some(values)
}

/// A Wyrd error as a structured tool failure keeping its stable problem.
#[must_use]
pub fn tool_error(error: &WyrdError) -> ToolError {
    let problem = error.problem();
    ToolError::StructuredInvocation(Box::new(StructuredInvocationError {
        code: problem.code,
        status: problem.status,
        title: problem.title,
        detail: problem.detail,
        remediation: problem.remediation,
        safe_details: Some(problem.details),
    }))
}

/// Why a session stopped.
#[derive(Debug, Clone)]
enum Stop {
    /// A call failed with the host's own [`BlockError`]: process capacity
    /// was refused, or `code.run` hit a time limit or its program failed.
    Block(BlockError),
    /// A request came after the allowance was spent.
    Exhausted(u32),
}

impl Stop {
    /// The invocation error this stop decides.
    fn error(&self) -> BlockError {
        match self {
            Self::Block(error) => error.clone(),
            Self::Exhausted(limit) => {
                let error = exhausted(*limit);
                BlockError::Terminal {
                    reason: format!("{}: {}", error.code(), error.problem().detail),
                }
            }
        }
    }
}

/// The catalog error of a request past a `limit`-request allowance.
fn exhausted(limit: u32) -> WyrdError {
    WyrdError::VerificationToolBudgetExceeded {
        message: format!("the invocation already made its {limit} allowed tool requests"),
        details: json!({"max_calls": limit}),
    }
}

/// One session's stop: the first cause wins and stays raised.
#[derive(Clone)]
struct Halt {
    /// The first stop; unset until one is raised. A watch channel so the
    /// executor can wait for it without missing a stop raised before it
    /// subscribed.
    stop: Arc<watch::Sender<Option<Stop>>>,
}

impl Default for Halt {
    /// An unraised halt.
    fn default() -> Self {
        Self {
            stop: Arc::new(watch::channel(None).0),
        }
    }
}

impl Halt {
    /// Raise `stop` unless an earlier stop is already raised.
    fn raise(&self, stop: Stop) {
        self.stop.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(stop);
            }
            first
        });
    }

    /// Whether a stop is raised.
    fn is_raised(&self) -> bool {
        self.stop.borrow().is_some()
    }

    /// Resolves once a stop is raised.
    async fn raised(&self) {
        let mut raised = self.stop.subscribe();
        // The sender lives in `self`, so the wait cannot observe a closed
        // channel; an error would only mean no stop can ever be raised.
        if raised.wait_for(Option::is_some).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Raise a stop when `error` is the host's own failure rather than the
    /// recipient's to see: a [`BlockError`] cause, which a host attaches to
    /// a call refused process capacity and to a `code.run` stopped by a time
    /// limit or failed by its program, or the structured
    /// `WYRD_VALA_429_QUERY_QUEUE_FULL` problem of a query refused a place
    /// in this process's Oracle queue, which stops it busy.
    fn observe(&self, error: &ToolError) {
        match error {
            ToolError::Invocation {
                cause: Some(cause), ..
            } => {
                if let Some(error) = cause.downcast_ref::<BlockError>() {
                    self.raise(Stop::Block(error.clone()));
                }
            }
            ToolError::StructuredInvocation(problem)
                if problem.code == BifrostError::QueryQueueFull.code() =>
            {
                self.raise(Stop::Block(BlockError::Busy {
                    reason: format!("{}: {}", problem.code, problem.detail),
                }));
            }
            _ => {}
        }
    }
}

/// One tool an attempt may call.
struct Declared {
    /// The identity its record names.
    id: ToolId,
    /// The pinned `Mcp` Card of an external tool.
    card: Option<CardRef>,
    /// The catalog ID the model names it by: a built-in's wire name, or an
    /// external tool's `<Mcp Card name>.<upstream tool>`. A display name,
    /// never authorization identity.
    name: String,
    /// The executable tool.
    inner: Arc<dyn AgentTool>,
}

/// What every call of one attempt shares, whichever its origin.
struct Dispatch {
    /// The tools the attempt may call: built-ins, then external tools.
    declared: Vec<Declared>,
    /// What runs `code.run` with a bridge.
    code: Option<Arc<dyn CodeTool>>,
    /// Bounds of every call.
    limits: ToolLimits,
    /// The logical invocation's records and allowance.
    calls: ToolCalls,
    /// The session's stop.
    halt: Halt,
    /// Active operations other than `code.run`.
    permits: Arc<Semaphore>,
}

impl Dispatch {
    /// Where declared built-in `tool` sits in [`Self::declared`].
    fn declared(&self, tool: BuiltinTool) -> Option<usize> {
        self.declared
            .iter()
            .position(|declared| declared.id == tool)
    }

    /// Spend one request of the invocation's allowance.
    ///
    /// # Errors
    /// Returns `WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED` and raises the
    /// session's halt once the allowance is spent, or when the session
    /// already stopped, so no further work starts.
    fn spend(&self) -> Result<(), ToolError> {
        if self.halt.is_raised() {
            return Err(stopped());
        }
        if self.calls.spend(self.limits.max_calls) {
            return Ok(());
        }
        self.halt.raise(Stop::Exhausted(self.limits.max_calls));
        Err(tool_error(&exhausted(self.limits.max_calls)))
    }

    /// Run the admitted tool at `at` with `args` for `recipient` and record
    /// it.
    ///
    /// Arguments must be one JSON object within the argument limit, checked
    /// before anything is recorded. The record then starts, before the call
    /// waits for one of the concurrency permits every operation except
    /// `code.run` holds, so a call cancelled while waiting is still recorded.
    /// A session stopped before the permit is granted ends the wait, and one
    /// stopped while it was granted invokes nothing; either way the record
    /// stays unfinished and settles as cancelled. A result larger than the
    /// result limit is replaced by an error, so the recipient never receives
    /// it and the record shows no returned bytes. A failed call records its
    /// error prefixed with its stable Wyrd code; a host failure also halts
    /// the session (see [`Halt::observe`]). A successful call's record
    /// finishes only when its [`Delivery`] is delivered.
    ///
    /// # Errors
    /// Returns [`ToolError::InvalidInput`] for arguments that are not an
    /// object or exceed the limit, [`ToolError::Invocation`] once the
    /// session stopped and for an oversized or unserializable result, or
    /// the tool's own error.
    ///
    /// # Panics
    /// Panics when `at` is past the declared tools, which no caller passes.
    async fn call(
        self: &Arc<Self>,
        at: usize,
        call_id: Option<&str>,
        args: Value,
        recipient: ToolRecipient,
    ) -> Result<Delivery, ToolError> {
        if !args.is_object() {
            return Err(ToolError::InvalidInput(
                "tool arguments must be one JSON object".to_owned(),
            ));
        }
        let max = self.limits.max_argument_bytes;
        if serde_json::to_writer(&mut Capped::new(max), &args).is_err() {
            return Err(ToolError::InvalidInput(format!(
                "the arguments exceed the {max}-byte tool argument limit"
            )));
        }
        let tool = &self.declared[at];
        let code_run = tool.id == BuiltinTool::CodeRun;
        let mut record = ToolCallRecord {
            tool: tool.id.clone(),
            mcp_card: tool.card.clone(),
            arguments: args.clone(),
            recipient,
            output_sha256: None,
            returned_bytes: 0,
            error: None,
        };
        let slot = self.calls.start(record.clone());
        let result = match (&self.code, code_run) {
            (Some(code), true) => code
                .run(
                    args,
                    ToolBridge {
                        dispatch: Arc::clone(self),
                    },
                )
                .await
                .map(ToolOutput::from),
            (_, true) => self.invoke(at, call_id, args).await,
            _ => {
                let permit = Mutex::new(Some(self.permit().await?));
                ACTIVE.scope(permit, self.invoke(at, call_id, args)).await
            }
        };
        let result = result.and_then(|output| {
            // Encoding stops at the limit, so an oversized result never
            // allocates more than the limit. Media counts toward the limit
            // and the digest after the value.
            let mut writer = Capped::new(self.limits.max_result_bytes);
            let encoded = serde_json::to_writer(&mut writer, &output.value).and_then(|()| {
                if output.media.is_empty() {
                    Ok(())
                } else {
                    serde_json::to_writer(&mut writer, &output.media)
                }
            });
            match encoded {
                Ok(()) => {}
                Err(error) if error.is_io() => {
                    return Err(over_result_limit(self.limits.max_result_bytes));
                }
                Err(error) => return Err(ToolError::OutputSerialization(error.to_string())),
            }
            Ok((output, writer.bytes))
        });
        match result {
            Ok((ToolOutput { value, media }, bytes)) => {
                record.output_sha256 = Some(Sha256Hex::digest(&bytes));
                record.returned_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                Ok(Delivery {
                    value,
                    media,
                    calls: self.calls.clone(),
                    slot,
                    record,
                })
            }
            Err(error) => {
                self.halt.observe(&error);
                self.calls.finish(slot, failed(record, &error));
                Err(error)
            }
        }
    }

    /// Invoke the declared tool at `at` with `args`, for provider call
    /// `call_id` when the model made the request; only such a call keeps
    /// the media the tool returns.
    ///
    /// # Errors
    /// Returns the tool's own error.
    ///
    /// # Panics
    /// Panics when `at` is past the declared tools, which no caller passes.
    async fn invoke(
        &self,
        at: usize,
        call_id: Option<&str>,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let inner = &self.declared[at].inner;
        match call_id {
            Some(call_id) => inner.invoke_content(call_id, args).await,
            None => inner.invoke(args).await.map(ToolOutput::from),
        }
    }

    /// One concurrency permit, unless the session stops first.
    ///
    /// # Errors
    /// Returns [`ToolError::Invocation`] when the session stopped before or
    /// while the permit was granted, so nothing is invoked after a stop.
    ///
    /// # Panics
    /// Panics when the semaphore is closed, which the session never does.
    async fn permit(&self) -> Result<OwnedSemaphorePermit, ToolError> {
        let permit = tokio::select! {
            permit = Arc::clone(&self.permits).acquire_owned() => {
                permit.expect("the session never closes its permits")
            }
            () = self.halt.raised() => return Err(stopped()),
        };
        if self.halt.is_raised() {
            return Err(stopped());
        }
        Ok(permit)
    }
}

tokio::task_local! {
    /// The concurrency permit of the call whose tool is being invoked.
    static ACTIVE: Mutex<Option<OwnedSemaphorePermit>>;
}

/// Take the concurrency permit of the call now invoking this tool, so the
/// blocking work it starts keeps the permit until that work ends, even when
/// the call is dropped first.
///
/// `None` outside a permit-holding call, such as `code.run`, or once taken.
#[must_use]
pub fn hold_permit() -> Option<OwnedSemaphorePermit> {
    ACTIVE
        .try_with(|permit| permit.lock().unwrap_or_else(PoisonError::into_inner).take())
        .ok()
        .flatten()
}

/// `future` holding the concurrency permit of the call now invoking this
/// tool, for a tool that runs its work on another task: the permit moves
/// with the work, so [`hold_permit`] inside `future` takes it as it would in
/// the call itself, and dropping `future` releases it unless blocking work
/// took it first.
///
/// Outside a permit-holding call, `future` holds none.
pub fn carry_permit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    ACTIVE.scope(Mutex::new(hold_permit()), future)
}

/// The refusal of a result past the session's `max`-byte result limit.
fn over_result_limit(max: usize) -> ToolError {
    ToolError::Invocation {
        detail: format!("the result exceeds the {max}-byte tool result limit"),
        cause: None,
    }
}

/// The refusal of a request once the session stopped.
fn stopped() -> ToolError {
    ToolError::Invocation {
        detail: "the tool session stopped".to_owned(),
        cause: None,
    }
}

/// `record` as delivering no value because of `error`, which it keeps
/// prefixed with its stable Wyrd code.
fn failed(mut record: ToolCallRecord, error: &ToolError) -> ToolCallRecord {
    record.output_sha256 = None;
    record.returned_bytes = 0;
    record.error = Some(format!("{}: {error}", WyrdError::from(error).code()));
    record
}

/// A successful call's value, recorded as returned only once delivered.
///
/// The record already carries the value's digest and size, but its call
/// stays unfinished until [`Self::deliver`]: dropping the delivery, as when
/// a program ends before Python receives the value, settles the record as
/// cancelled with no digest, and [`Self::refuse`] records why the value
/// could not be handed over.
pub struct Delivery {
    /// The result.
    value: Value,
    /// Media returned with the result, for a model's provider call.
    media: Vec<skald_spec::MediaRef>,
    /// The logical invocation's records.
    calls: ToolCalls,
    /// The call's record slot.
    slot: usize,
    /// The finished record.
    record: ToolCallRecord,
}

impl Delivery {
    /// The result about to be delivered.
    #[must_use]
    pub const fn value(&self) -> &Value {
        &self.value
    }

    /// Record the value as returned to its recipient and hand it over.
    pub fn deliver(self) -> Value {
        self.calls.finish(self.slot, self.record);
        self.value
    }

    /// Record the value and its media as returned to the model and hand
    /// both over.
    fn deliver_content(self) -> ToolOutput {
        self.calls.finish(self.slot, self.record);
        ToolOutput {
            value: self.value,
            media: self.media,
        }
    }

    /// Record that the value never reached its recipient because of
    /// `error`, such as a value Python cannot represent.
    pub fn refuse(self, error: &ToolError) {
        self.calls.finish(self.slot, failed(self.record, error));
    }
}

/// The nested-call entry `code.run` hands its program.
///
/// Each request spends the invocation's allowance, resolves only a declared
/// built-in other than `code.run`, `fs.write`, or `publish`, and then runs through the same recorded
/// path as a direct call, recorded with recipient `code`.
pub struct ToolBridge {
    /// The attempt's shared dispatch.
    dispatch: Arc<Dispatch>,
}

impl ToolBridge {
    /// Call the declared built-in named `name` with `args`.
    ///
    /// # Errors
    /// Returns `WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED` once the
    /// allowance is spent, `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` for a name
    /// that is not a declared built-in or is one [`Self::resolve`] keeps from
    /// code, and otherwise the
    /// recorded call's errors. Check [`Self::halted`] after any error: a
    /// halted session must not continue. The value counts as returned only
    /// once the [`Delivery`] is delivered to the program.
    pub async fn call(&self, name: &str, args: Value) -> Result<Delivery, ToolError> {
        self.dispatch.spend()?;
        let tool = self.resolve(name)?;
        self.dispatch
            .call(tool, None, args, ToolRecipient::Code)
            .await
    }

    /// Refuse a request to `name` whose arguments could not be read as JSON
    /// for `reason`, spending and resolving it as [`Self::call`] does.
    ///
    /// Returns the budget or unavailable-target error when one applies and
    /// otherwise invalid input; nothing is dispatched or recorded.
    #[must_use]
    pub fn refuse(&self, name: &str, reason: String) -> ToolError {
        match self.dispatch.spend().and_then(|()| self.resolve(name)) {
            Ok(_) => ToolError::InvalidInput(reason),
            Err(error) => error,
        }
    }

    /// The declared built-in `name` names, never `code.run`, `fs.write`, or
    /// `publish`.
    ///
    /// Code already writes its private `/work` directly, and a nested
    /// request has no provider call identity a publication could replay
    /// under, so neither writable tool is reachable from code.
    ///
    /// # Errors
    /// Returns `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` for any other name.
    fn resolve(&self, name: &str) -> Result<usize, ToolError> {
        BuiltinTool::from_name(name)
            .filter(|tool| {
                !matches!(
                    tool,
                    BuiltinTool::CodeRun | BuiltinTool::FsWrite | BuiltinTool::Publish
                )
            })
            .and_then(|tool| self.dispatch.declared(tool))
            .ok_or_else(|| {
                tool_error(&WyrdError::AgentToolNotInAgent {
                    message: "code may call only the Agent's declared tools other than \
                              code.run, fs.write, and publish"
                        .to_owned(),
                    details: json!({}),
                })
            })
    }

    /// Whether the session stopped, so the program must end without a
    /// result: its allowance is spent or a call was refused capacity.
    #[must_use]
    pub fn halted(&self) -> bool {
        self.dispatch.halt.is_raised()
    }

    /// Largest compact JSON argument object of one request, in bytes.
    #[must_use]
    pub fn max_argument_bytes(&self) -> usize {
        self.dispatch.limits.max_argument_bytes
    }

    /// Largest compact JSON result one request delivers, in bytes.
    #[must_use]
    pub fn max_result_bytes(&self) -> usize {
        self.dispatch.limits.max_result_bytes
    }
}

/// The attempt's selected tools as the controls see them.
struct Selected {
    /// The attempt's shared dispatch.
    dispatch: Arc<Dispatch>,
    /// The selected tools by catalog ID, each naming its declared position.
    catalog: Catalog<usize>,
}

/// One of the three fixed model-facing controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    /// `wyrd.search_tools`: one bounded page of selected tools.
    Search,
    /// `wyrd.describe_tool`: one selected tool's exact definition.
    Describe,
    /// `wyrd.tool`: invoke one selected tool.
    Invoke,
}

impl Control {
    /// The logical dotted name.
    const fn logical(self) -> &'static str {
        match self {
            Self::Search => "wyrd.search_tools",
            Self::Describe => "wyrd.describe_tool",
            Self::Invoke => "wyrd.tool",
        }
    }

    /// The provider-safe name the model calls.
    const fn name(self) -> &'static str {
        match self {
            Self::Search => "wyrd_search_tools",
            Self::Describe => "wyrd_describe_tool",
            Self::Invoke => "wyrd_tool",
        }
    }

    /// The fixed description, which carries the discovery instructions.
    const fn description(self) -> &'static str {
        match self {
            Self::Search => {
                "Browse or search the tools selected for this Agent. Call {} once (no query) to \
                 browse up to 20 selected tools at once instead of making separate keyword \
                 searches; only pass query/source when the catalog has more than one page. Then \
                 describe all needed tools in one wyrd_describe_tool({\"tools\": [...]}) call \
                 and batch independent wyrd_tool calls in one response. If a code-execution tool \
                 (such as code.run) is listed, prefer chaining multi-step JSON tool calls in one \
                 script and invoke media/image tools directly. Every request counts toward the \
                 tool-call allowance."
            }
            Self::Describe => {
                "Return exact descriptions and argument JSON Schemas for selected tools. Pass \
                 {\"tools\": [\"id1\", \"id2\", ...]} (up to 10 IDs) to describe every tool you \
                 need in ONE call, or {\"tool\": \"id\"} for a single tool. A tool whose ID and \
                 arguments are already known needs no re-description. Describing grants nothing: \
                 the tool authorizes its target when invoked."
            }
            Self::Invoke => {
                "Invoke one selected tool with {\"tool\": <ID from wyrd_search_tools>, \
                 \"arguments\": <object matching its schema from wyrd_describe_tool>}; \
                 independent wyrd_tool calls may be emitted in parallel in one response. Returns \
                 that tool's own result or error. A tool whose ID and argument contract are \
                 already known needs no search or describe first."
            }
        }
    }

    /// The fixed argument schema.
    fn input_schema(self) -> Value {
        match self {
            Self::Search => schema_for::<SearchToolsRequest>(),
            Self::Describe => schema_for::<DescribeToolRequest>(),
            Self::Invoke => schema_for::<InvokeToolRequest>(),
        }
        .to_value()
    }

    /// The fixed result schema of a discovery control; `wyrd.tool` returns
    /// the selected tool's own result.
    fn output_schema(self) -> Value {
        match self {
            Self::Search => schema_for::<SearchToolsResponse>().to_value(),
            Self::Describe => schema_for::<ToolDefinition>().to_value(),
            Self::Invoke => Value::Null,
        }
    }

    /// The closed envelope every request of this control must match.
    const fn shape(self) -> &'static str {
        match self {
            Self::Search => "optional query, source, limit (1 to 20), and cursor",
            Self::Describe => {
                "{\"tools\": [<1 to 10 selected tool IDs>]} or {\"tool\": <selected tool ID>}"
            }
            Self::Invoke => {
                "{\"tool\": <selected tool ID>, \"arguments\": <object>} and no other fields"
            }
        }
    }
}

/// What one control request answered.
enum Answer {
    /// A discovery result, answered locally.
    Found(Value),
    /// The selected tool's admitted call, recorded under its own identity.
    Called(Box<Delivery>),
}

/// A control as the model calls it.
///
/// Every request spends one unit of the invocation's allowance, first,
/// whatever it asks and however it fails, and its whole argument object is
/// held to the session's argument limit. Search and describe answer from the
/// attempt's selected catalog and run nothing; their answers are held to the
/// session's result limit, refused whole when past it. `wyrd.tool` resolves
/// one selected ID, validates its nested arguments against that tool's own
/// schema, and runs it through [`Dispatch::call`] without spending again: the
/// record names the underlying tool with recipient `model` and this
/// provider call's ID, so `publish` keeps its replay anchor. The controls are
/// not catalogued, so none can reach another.
struct ControlTool {
    /// Which control this is.
    control: Control,
    /// The selected tools.
    selected: Arc<Selected>,
}

impl ControlTool {
    /// Answer one request for provider call `call_id`.
    ///
    /// # Errors
    /// Returns the spend refusal, [`ToolError::InvalidInput`] for an
    /// oversized or malformed request, an invalid search, or arguments the
    /// selected schema refuses, [`ToolError::Invocation`] for a search page
    /// or description past the result limit,
    /// `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` for an ID outside the selection,
    /// and otherwise the [`Dispatch::call`] failures.
    async fn answer(&self, call_id: Option<&str>, args: Value) -> Result<Answer, ToolError> {
        let dispatch = &self.selected.dispatch;
        dispatch.spend()?;
        let max = dispatch.limits.max_argument_bytes;
        if serde_json::to_writer(&mut Capped::new(max), &args).is_err() {
            return Err(ToolError::InvalidInput(format!(
                "the {} request exceeds the {max}-byte tool argument limit",
                self.control.logical()
            )));
        }
        let malformed = || {
            ToolError::InvalidInput(format!(
                "{} takes {}",
                self.control.logical(),
                self.control.shape()
            ))
        };
        let catalog = &self.selected.catalog;
        match self.control {
            Control::Search => {
                let request: SearchToolsRequest =
                    serde_json::from_value(args).map_err(|_| malformed())?;
                let page = catalog
                    .search(
                        &Search {
                            query: request.query.as_deref(),
                            group: request.source.as_deref(),
                            effect: None,
                            limit: request.limit,
                            cursor: request.cursor.as_deref(),
                        },
                        |_| true,
                    )
                    .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
                found(
                    dispatch.limits.max_result_bytes,
                    &SearchToolsResponse {
                        tools: page
                            .items
                            .into_iter()
                            .map(|(entry, _)| ToolSummary {
                                tool: entry.id.clone(),
                                summary: entry.summary.clone(),
                                source: entry.group.clone(),
                                effect: entry.effect,
                            })
                            .collect(),
                        next_cursor: page.next_cursor,
                    },
                )
            }
            Control::Describe => {
                let request: DescribeToolRequest =
                    serde_json::from_value(args).map_err(|_| malformed())?;
                let build_definition = |tool_id: &str| -> Result<ToolDefinition, ToolError> {
                    let (entry, &at) = selected(catalog, tool_id)?;
                    let inner = &dispatch.declared[at].inner;
                    let output_schema = inner.output_schema();
                    Ok(ToolDefinition {
                        tool: entry.id.clone(),
                        description: inner.description().to_owned(),
                        input_schema: compact_schema_for_llm(entry.input_schema.clone()),
                        output_schema: (!output_schema.is_null())
                            .then(|| compact_schema_for_llm(output_schema)),
                        source: entry.group.clone(),
                        effect: entry.effect,
                        authorization: Authorization::EvaluatedOnCall,
                    })
                };
                let tool_opt = request.tool.filter(|s| !s.trim().is_empty());
                let tools_opt = request.tools;
                match (tool_opt, tools_opt) {
                    (Some(tool_id), None) => {
                        let definition = build_definition(&tool_id)?;
                        found(dispatch.limits.max_result_bytes, &definition)
                    }
                    (None, Some(tool_ids))
                        if !tool_ids.is_empty() && tool_ids.len() <= MAX_DESCRIBE_TOOLS =>
                    {
                        let mut seen = HashSet::with_capacity(tool_ids.len());
                        let mut definitions = Vec::with_capacity(tool_ids.len());
                        for tool_id in tool_ids {
                            if !seen.insert(tool_id.clone()) {
                                continue;
                            }
                            definitions.push(build_definition(&tool_id)?);
                        }
                        found(
                            dispatch.limits.max_result_bytes,
                            &ToolDefinitionsResponse { tools: definitions },
                        )
                    }
                    _ => Err(malformed()),
                }
            }
            Control::Invoke => {
                // Gemini projects open-object `arguments` as a JSON-encoded
                // object string; normalize only this field back into a JSON
                // object before validating `InvokeToolRequest` and the target
                // tool's schema.
                let mut args = args;
                if let Some(obj) = args.as_object_mut()
                    && let Some(Value::String(raw_json)) = obj.get("arguments")
                {
                    let parsed: Value = serde_json::from_str(raw_json).map_err(|error| {
                        ToolError::InvalidInput(format!(
                            "wyrd.tool `arguments` string must be valid JSON object: {error}"
                        ))
                    })?;
                    if !parsed.is_object() {
                        return Err(ToolError::InvalidInput(
                            "wyrd.tool `arguments` string must decode to a JSON object".to_owned(),
                        ));
                    }
                    obj.insert("arguments".to_owned(), parsed);
                }
                let request: InvokeToolRequest =
                    serde_json::from_value(args).map_err(|_| malformed())?;
                let (entry, &at) = selected(catalog, &request.tool)?;
                let arguments = Value::Object(request.arguments);
                catalog
                    .validate(&entry.id, &arguments)
                    .map_err(ToolError::InvalidInput)?;
                dispatch
                    .call(at, call_id, arguments, ToolRecipient::Model)
                    .await
                    .map(|delivery| Answer::Called(Box::new(delivery)))
            }
        }
    }
}

/// `value` as a discovery answer within the session's `max`-byte result
/// limit, the same limit an invoked tool's result is held to. An oversized
/// answer is refused whole, never truncated, so a described schema is
/// always exact.
///
/// # Errors
/// Returns [`ToolError::Invocation`] when `value` encodes past `max`, and
/// [`ToolError::OutputSerialization`] when it does not encode.
fn found(max: usize, value: &impl serde::Serialize) -> Result<Answer, ToolError> {
    let value = serde_json::to_value(value)
        .map_err(|error| ToolError::OutputSerialization(error.to_string()))?;
    match serde_json::to_writer(&mut Capped::new(max), &value) {
        Ok(()) => Ok(Answer::Found(value)),
        Err(error) if error.is_io() => Err(over_result_limit(max)),
        Err(error) => Err(ToolError::OutputSerialization(error.to_string())),
    }
}

/// The selected tool `id` names.
///
/// # Errors
/// Returns `WYRD_AGENT_404_TOOL_NOT_IN_AGENT` for any ID outside the
/// selection, the controls' own names included.
fn selected<'a>(
    catalog: &'a Catalog<usize>,
    id: &str,
) -> Result<(&'a Entry, &'a usize), ToolError> {
    catalog.get(id).ok_or_else(|| {
        tool_error(&WyrdError::AgentToolNotInAgent {
            message: "the tool is not selected for this Agent; call wyrd_search_tools for the \
                      selected tools"
                .to_owned(),
            details: json!({}),
        })
    })
}

#[async_trait]
impl AgentTool for ControlTool {
    /// The provider-safe control name.
    fn name(&self) -> &str {
        self.control.name()
    }

    /// The fixed description and instructions.
    fn description(&self) -> &str {
        self.control.description()
    }

    /// The fixed argument schema.
    fn input_schema(&self) -> Value {
        self.control.input_schema()
    }

    /// The fixed result schema, `null` for `wyrd.tool`.
    fn output_schema(&self) -> Value {
        self.control.output_schema()
    }

    /// Answer a request made outside any provider call.
    ///
    /// # Errors
    /// Returns [`ControlTool::answer`] failures.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        Ok(match self.answer(None, args).await? {
            Answer::Found(value) => value,
            Answer::Called(delivery) => (*delivery).deliver(),
        })
    }

    /// Answer the model's provider call `call_id`; an invocation records the
    /// underlying tool under it, as `publish` retains its content.
    ///
    /// # Errors
    /// Returns [`ControlTool::answer`] failures.
    async fn invoke_call(&self, call_id: &str, args: Value) -> Result<Value, ToolError> {
        Ok(match self.answer(Some(call_id), args).await? {
            Answer::Found(value) => value,
            Answer::Called(delivery) => (*delivery).deliver(),
        })
    }

    /// Answer the model's provider call `call_id`, keeping the media the
    /// invoked tool returns.
    ///
    /// # Errors
    /// Returns [`ControlTool::answer`] failures.
    async fn invoke_content(&self, call_id: &str, args: Value) -> Result<ToolOutput, ToolError> {
        Ok(match self.answer(Some(call_id), args).await? {
            Answer::Found(value) => ToolOutput::from(value),
            Answer::Called(delivery) => (*delivery).deliver_content(),
        })
    }
}

/// Encoded bytes limited to `max`; a write past the limit fails without
/// growing the buffer.
struct Capped {
    /// What fit.
    bytes: Vec<u8>,
    /// Byte limit.
    max: usize,
}

impl Capped {
    /// Empty bytes limited to `max`.
    const fn new(max: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max,
        }
    }
}

impl std::io::Write for Capped {
    /// Append `buf` whole, or fail when it would pass the limit.
    ///
    /// # Errors
    /// Returns an IO error once the limit would be passed.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.max - self.bytes.len() {
            return Err(std::io::Error::other("the tool result limit is reached"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    /// Nothing is buffered.
    ///
    /// # Errors
    /// Never.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::{HostWork, ToolCallsOwner};

    /// Each attempt's references are its own: IDs issued concurrently from
    /// many threads are unique and resolve to their own citation, a clone
    /// shares them, and no other attempt's collection, whether concurrent,
    /// another check's or tenant's, or a retry's fresh one, resolves them.
    /// A passage `emit` does not show issues nothing.
    ///
    /// # Panics
    /// Panics when an ID repeats, resolves to another citation, or resolves
    /// outside its own attempt.
    #[test]
    fn references_resolve_only_in_the_attempt_that_issued_them() {
        use wyrd_spec::ids::SlotName;
        use wyrd_spec::verification::execution::{Citation, Locator};

        use super::EvidenceReferences;

        let line = |n: u32| Citation {
            slot: SlotName::new("evidence").expect("slot"),
            locator: Some(Locator::Lines { start: n, end: n }),
            quote: None,
        };
        let [mine, other] = [EvidenceReferences::new(), EvidenceReferences::new()];
        let attempts = [&mine, &other];
        // Each ID with its citation and the index of the attempt that issued it.
        let issued: Vec<(String, Citation, usize)> = std::thread::scope(|scope| {
            let workers: Vec<_> = (1..=8)
                .map(|n| {
                    let (mine, other) = (mine.clone(), other.clone());
                    scope.spawn(move || {
                        let mut ids = Vec::new();
                        for (attempt, references) in [&mine, &other].into_iter().enumerate() {
                            references.issue_with(&line(n), |id| {
                                ids.push((id.to_owned(), line(n), attempt));
                                true
                            });
                        }
                        ids
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("issues"))
                .collect()
        });
        let ids: std::collections::BTreeSet<&str> =
            issued.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids.len(), 16, "every issued ID is unique");
        for (id, citation, attempt) in &issued {
            let (owner, outsider) = (attempts[*attempt], attempts[1 - attempt]);
            assert_eq!(owner.resolve(id).as_ref(), Some(citation), "{id}");
            assert_eq!(
                outsider.resolve(id),
                None,
                "{id} resolves only where it was issued"
            );
            assert_eq!(
                EvidenceReferences::new().resolve(id),
                None,
                "a retry starts with none"
            );
        }
        let mut offered = String::new();
        assert!(!mine.issue_with(&line(9), |id| {
            offered = id.to_owned();
            false
        }));
        assert_eq!(
            mine.resolve(&offered),
            None,
            "an unshown passage issues nothing"
        );
        assert_eq!(mine.resolve("ref-0000000000000000-1"), None);
    }

    /// Host work a test holds until it releases it.
    fn held(release: &Arc<Notify>, ended: &Arc<AtomicBool>) -> super::Settlement {
        let (release, ended) = (Arc::clone(release), Arc::clone(ended));
        Box::pin(async move {
            release.notified().await;
            ended.store(true, Ordering::SeqCst);
        })
    }

    /// Whether `waiting` is still pending after five seconds, dropping it.
    async fn pending(waiting: impl Future<Output = ()>) -> bool {
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .is_err()
    }

    /// A settlement already being awaited stays owed when its waiter is
    /// dropped: concurrent waiters keep waiting for it, it moves with its
    /// dropped owner to the run's [`HostWork`], and every waiter there
    /// finishes only once the work ends.
    ///
    /// # Panics
    /// Panics when any waiter finishes before the held work ends, or the
    /// work is not owed once its waiter is dropped.
    #[tokio::test(start_paused = true)]
    async fn an_awaited_settlement_stays_owed_when_its_waiter_is_dropped() {
        let (release, ended) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
        let work = HostWork::default();
        let owner = ToolCallsOwner::default().adopted_by(&work);
        owner.handle().defer(held(&release, &ended));

        assert!(
            pending(owner.settle()).await,
            "the active waiter is dropped"
        );
        assert!(pending(owner.settle()).await, "a later waiter still waits");
        let concurrent = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), owner.settle()),
            tokio::time::timeout(Duration::from_secs(5), owner.settle()),
        );
        assert!(
            concurrent.0.is_err() && concurrent.1.is_err(),
            "a waiter behind another's poll does not infer completion"
        );
        drop(owner);
        assert!(
            pending(work.settle()).await,
            "the dropped owner's work moves"
        );
        assert!(pending(work.settle()).await, "and stays owed after a drop");

        let settling = tokio::spawn({
            let work = work.clone();
            async move { work.settle().await }
        });
        let observer = work.settle();
        tokio::pin!(observer);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), &mut observer)
                .await
                .is_err(),
            "a second waiter waits for the first's work"
        );
        assert!(!ended.load(Ordering::SeqCst));
        release.notify_one();
        observer.await;
        settling.await.expect("settled");
        assert!(ended.load(Ordering::SeqCst), "settlement follows the work");
        assert_eq!(format!("{work:?}"), "HostWork { pending: 0 }");
    }

    /// An invocation with nothing spent spends its allowance afresh and one
    /// with a recorded spend resumes from it; every admitted request reports
    /// its new count to the latest recorder, and a refused one reports
    /// nothing.
    ///
    /// # Panics
    /// Panics when a resumed allowance admits a request past its limit,
    /// refuses one within it, or reports a count other than the spent one.
    #[test]
    fn resumed_invocation_continues_from_its_recorded_spend() {
        let fresh = ToolCallsOwner::resumed(0).handle();
        assert!(fresh.spend(1));
        assert!(!fresh.spend(1), "the allowance holds one request");
        let known = ToolCallsOwner::resumed(2);
        let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&reported);
        known.record_with(std::sync::Arc::new(move |spent| {
            sink.lock().expect("sink").push(spent);
        }));
        assert!(known.handle().spend(4), "two of four spent leaves two");
        assert!(known.handle().spend(4));
        assert!(!known.handle().spend(4));
        assert_eq!(known.spent(), 4);
        assert_eq!(*reported.lock().expect("reports"), [3, 4]);
    }

    /// A strict `fs.read` double returning the `path` it was given.
    struct StrictRead;

    #[async_trait::async_trait]
    impl skald_tool::AgentTool for StrictRead {
        /// The built-in wire name.
        fn name(&self) -> &'static str {
            "fs.read"
        }

        /// A two-sentence description; search returns the first.
        fn description(&self) -> &'static str {
            "Read one workspace file. Returns its text."
        }

        /// One required string `path` and nothing else.
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false,
            })
        }

        /// Any object.
        fn output_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        /// Return the `path` back.
        ///
        /// # Errors
        /// Never fails.
        async fn invoke(
            &self,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, skald_tool::ToolError> {
            Ok(serde_json::json!({"text": args["path"]}))
        }
    }

    /// An external tool whose description is past the 1024-byte result
    /// limit, after a short first sentence that search summarizes.
    struct Verbose(String);

    #[async_trait::async_trait]
    impl skald_tool::AgentTool for Verbose {
        /// An upstream tool name.
        fn name(&self) -> &'static str {
            "verbose"
        }

        /// A short first sentence, then 2,000 more bytes.
        fn description(&self) -> &str {
            &self.0
        }

        /// Any object.
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        /// Any object.
        fn output_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        /// Return nothing.
        ///
        /// # Errors
        /// Never fails.
        async fn invoke(
            &self,
            _args: serde_json::Value,
        ) -> Result<serde_json::Value, skald_tool::ToolError> {
            Ok(serde_json::json!({}))
        }
    }

    /// The controls of a session selecting `tools` and `external` bound
    /// [`StrictRead`] sentinel tools of one `Mcp` Card, recording into
    /// `calls`.
    fn controls(
        tools: &[wyrd_spec::card::agent::BuiltinTool],
        external: usize,
        calls: &ToolCallsOwner,
    ) -> Vec<Arc<dyn skald_tool::AgentTool>> {
        let external = (0..external)
            .map(|_| Arc::new(StrictRead) as Arc<dyn skald_tool::AgentTool>)
            .collect();
        controls_over(tools, external, calls)
    }

    /// The controls of a session selecting `tools` and the `external` tools
    /// bound in order as `sentinel_<index>` of one `Mcp` Card, recording
    /// into `calls`, with a 1024-byte result limit.
    ///
    /// # Panics
    /// Panics when the double does not register or the selection does not
    /// resolve.
    fn controls_over(
        tools: &[wyrd_spec::card::agent::BuiltinTool],
        external: Vec<Arc<dyn skald_tool::AgentTool>>,
        calls: &ToolCallsOwner,
    ) -> Vec<Arc<dyn skald_tool::AgentTool>> {
        let registry = skald_tool::ToolRegistry::new();
        registry
            .register(Arc::new(StrictRead))
            .expect("the double registers");
        let card: wyrd_spec::reference::CardRef = serde_json::from_value(serde_json::json!({
            "kind": "Mcp", "name": "sentinels", "version": "1.0.0",
            "uid": "01900000-0000-7000-8000-000000000001",
        }))
        .expect("a fixed Card reference");
        let external = (0..)
            .zip(external)
            .map(|(at, inner)| super::ExternalBinding {
                tool: wyrd_spec::card::agent::ExternalTool {
                    mcp_card_uid: card.uid.clone().expect("the reference has a UID"),
                    tool: format!("sentinel_{at}"),
                },
                card: card.clone(),
                inner,
            })
            .collect();
        let limits = super::ToolLimits {
            max_result_bytes: 1024,
            max_argument_bytes: 256,
            max_calls: 64,
        };
        super::ToolSession::new(registry, limits, Box::new(()))
            .with_external(external)
            .resolve(tools, &calls.handle(), 4)
            .expect("the selection resolves")
    }

    /// Each control's provider-facing name, description, and both schemas.
    fn definitions(
        controls: &[Arc<dyn skald_tool::AgentTool>],
    ) -> Vec<(String, String, serde_json::Value, serde_json::Value)> {
        controls
            .iter()
            .map(|tool| {
                (
                    tool.name().to_owned(),
                    tool.description().to_owned(),
                    tool.input_schema(),
                    tool.output_schema(),
                )
            })
            .collect()
    }

    /// The model sees exactly the three controls whatever it selects: a
    /// selection with many bound tools leaves every name, description, and
    /// schema unchanged, and an empty selection exposes no tools at all.
    ///
    /// # Panics
    /// Panics when the definitions grow with the selection or an empty
    /// selection exposes a control.
    #[test]
    fn controls_are_fixed_and_an_empty_selection_exposes_none() {
        use wyrd_spec::card::agent::BuiltinTool;

        let calls = ToolCallsOwner::default();
        let one = definitions(&controls(&[BuiltinTool::FsRead], 0, &calls));
        let names: Vec<_> = one.iter().map(|(name, ..)| name.as_str()).collect();
        assert_eq!(
            names,
            ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"]
        );
        let many = definitions(&controls(&[BuiltinTool::FsRead], 200, &calls));
        assert_eq!(
            one, many,
            "selection grows the catalog, not the definitions"
        );
        assert!(controls(&[], 0, &calls).is_empty());
        assert_eq!(calls.spent(), 0, "resolving spends nothing");
    }

    /// Search, describe, and invoke each spend exactly one request, success
    /// or failure, and an invocation is not charged again by the tool it
    /// runs. Search pages the selection with summaries, describe returns the
    /// exact schema, and an invocation is recorded under the underlying
    /// tool with recipient `model`. Unselected IDs and the controls' own
    /// names are not in the selection, so nothing recurses; nested
    /// arguments the tool's schema refuses, extra envelope fields, and
    /// oversized requests are refused before any call starts.
    ///
    /// # Panics
    /// Panics when a request spends other than once, a refusal starts a
    /// call, or an answer or record differs.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_control_request_spends_once_and_refuses_outside_its_selection() {
        use serde_json::json;
        use skald_tool::ToolError;
        use wyrd_spec::card::agent::BuiltinTool;
        use wyrd_spec::verification::execution::ToolRecipient;

        let calls = ToolCallsOwner::default();
        let tools = controls(&[BuiltinTool::FsRead], 2, &calls);
        let [search, describe, invoke] = [&tools[0], &tools[1], &tools[2]];

        let page = search
            .invoke_call("call_search", json!({"source": "wyrd"}))
            .await
            .expect("search answers");
        assert_eq!(
            page,
            json!({"tools": [{
                "tool": "fs.read", "summary": "Read one workspace file.",
                "source": "wyrd", "effect": "read",
            }]}),
        );
        assert_eq!(calls.spent(), 1);
        let page = search
            .invoke_call("call_page", json!({"limit": 2}))
            .await
            .expect("search pages");
        assert_eq!(page["tools"].as_array().map(Vec::len), Some(2));
        assert!(page["next_cursor"].is_string(), "{page}");
        assert_eq!(calls.spent(), 2);

        let definition = describe
            .invoke_call("call_describe", json!({"tool": "sentinels.sentinel_1"}))
            .await
            .expect("describe answers");
        assert_eq!(
            definition["input_schema"],
            skald_tool::AgentTool::input_schema(&StrictRead)
        );
        assert_eq!(definition["effect"], "write");
        assert_eq!(definition["authorization"], "evaluated_on_call");
        assert_eq!(calls.spent(), 3);

        let read = invoke
            .invoke_call(
                "call_read",
                json!({"tool": "fs.read", "arguments": {"path": "/inputs/a.txt"}}),
            )
            .await
            .expect("the selected tool runs");
        assert_eq!(read, json!({"text": "/inputs/a.txt"}));
        assert_eq!(calls.spent(), 4, "the invoked tool spends nothing more");

        let refused = [
            (
                invoke,
                json!({"tool": "fs.write", "arguments": {"path": "/a"}}),
            ),
            (invoke, json!({"tool": "wyrd.tool", "arguments": {}})),
            (
                invoke,
                json!({"tool": "wyrd_search_tools", "arguments": {}}),
            ),
            (describe, json!({"tool": "wyrd_describe_tool"})),
            (invoke, json!({"tool": "fs.read", "arguments": {"path": 7}})),
            (
                invoke,
                json!({"tool": "fs.read", "arguments": {"path": "/a"}, "x": 1}),
            ),
            (
                invoke,
                json!({"tool": "fs.read", "arguments": {"path": "a".repeat(300)}}),
            ),
            (search, json!({"query": "read", "cursor": "not a cursor"})),
        ];
        for (at, (control, request)) in (0_u32..).zip(&refused) {
            let error = control
                .invoke_call("call_refused", request.clone())
                .await
                .expect_err("the request is refused");
            match at {
                0..=3 => assert!(
                    matches!(&error, ToolError::StructuredInvocation(problem)
                        if problem.code == "WYRD_AGENT_404_TOOL_NOT_IN_AGENT"),
                    "{request}: {error:?}"
                ),
                _ => assert!(
                    matches!(error, ToolError::InvalidInput(_)),
                    "{request}: {error:?}"
                ),
            }
            assert_eq!(calls.spent(), 5 + at, "{request} spends once");
        }

        let records = calls.settled();
        assert_eq!(records.len(), 1, "only the admitted invocation is recorded");
        assert_eq!(records[0].tool, BuiltinTool::FsRead);
        assert_eq!(records[0].arguments, json!({"path": "/inputs/a.txt"}));
        assert_eq!(records[0].recipient, ToolRecipient::Model);
    }

    /// A search page or a description past the session's result limit is
    /// refused whole rather than truncated, spending its one request and
    /// recording nothing, and the next in-bound answer is exact.
    ///
    /// # Panics
    /// Panics when an oversized answer reaches the caller, a request spends
    /// other than once, or an in-bound answer differs.
    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_answers_past_the_result_limit_are_refused_whole() {
        use serde_json::json;
        use skald_tool::ToolError;
        use wyrd_spec::card::agent::BuiltinTool;

        let calls = ToolCallsOwner::default();
        let mut external: Vec<Arc<dyn skald_tool::AgentTool>> = (0..20)
            .map(|_| Arc::new(StrictRead) as Arc<dyn skald_tool::AgentTool>)
            .collect();
        external.push(Arc::new(Verbose(format!(
            "Describe at length. {}",
            "x".repeat(2000)
        ))));
        let tools = controls_over(&[BuiltinTool::FsRead], external, &calls);
        let [search, describe] = [&tools[0], &tools[1]];

        for (control, request) in [
            (search, json!({"limit": 20})),
            (describe, json!({"tool": "sentinels.sentinel_20"})),
        ] {
            let error = control
                .invoke_call("call_oversized", request.clone())
                .await
                .expect_err("the answer is past the limit");
            assert!(
                matches!(&error, ToolError::Invocation { detail, .. }
                    if detail == "the result exceeds the 1024-byte tool result limit"),
                "{request}: {error:?}"
            );
        }
        assert_eq!(calls.spent(), 2, "each refused request spends once");

        let page = search
            .invoke_call("call_page", json!({"query": "at length"}))
            .await
            .expect("an in-bound page answers");
        assert_eq!(
            page,
            json!({"tools": [{
                "tool": "sentinels.sentinel_20", "summary": "Describe at length.",
                "source": "sentinels", "effect": "write",
            }]}),
        );
        let definition = describe
            .invoke_call("call_describe", json!({"tool": "sentinels.sentinel_0"}))
            .await
            .expect("an in-bound description answers");
        assert_eq!(
            definition["input_schema"],
            skald_tool::AgentTool::input_schema(&StrictRead)
        );
        assert_eq!(
            definition["description"],
            skald_tool::AgentTool::description(&StrictRead)
        );
        assert_eq!(calls.spent(), 4);
        assert!(calls.settled().is_empty(), "discovery records no call");
    }

    #[test]
    fn compact_schema_for_llm_shrinks_run_query_losslessly() {
        use serde_json::json;

        let raw = super::schema_for::<wyrd_spec::experiment::RunQuery>().to_value();
        let raw_bytes = serde_json::to_string(&raw).expect("raw json").len();
        let compacted = super::compact_schema_for_llm(raw);
        let compacted_bytes = serde_json::to_string(&compacted)
            .expect("compacted json")
            .len();

        assert!(
            compacted_bytes * 10 < raw_bytes * 8,
            "expected >=20% schema byte reduction: raw={raw_bytes}B compacted={compacted_bytes}B"
        );
        assert!(compacted.get("$schema").is_none());
        assert!(compacted.get("title").is_none());
        // CardKind collapses from oneOf of consts into a compact string enum.
        let card_kind = &compacted["$defs"]["CardKind"];
        assert_eq!(card_kind["type"], json!("string"));
        assert!(card_kind["enum"].is_array());
        assert!(card_kind.get("oneOf").is_none());
        // Property literally named `title` must be preserved.
        let with_title_prop = super::compact_schema_for_llm(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "OuterTitle",
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "First sentence. Second sentence dropped.",
                    "x-wyrd-serialized": {"type": "string"}
                }
            },
            "required": ["title"]
        }));
        assert_eq!(
            with_title_prop["properties"]["title"]["description"],
            json!("First sentence.")
        );
        assert!(
            with_title_prop["properties"]["title"]
                .get("x-wyrd-serialized")
                .is_none()
        );
        assert_eq!(with_title_prop["required"], json!(["title"]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn batch_describe_returns_deduplicated_definitions_and_rejects_invalid_envelopes() {
        use serde_json::json;
        use wyrd_spec::card::agent::BuiltinTool;

        let calls = ToolCallsOwner::default();
        let controls = controls_over(
            &[BuiltinTool::FsRead],
            vec![Arc::new(StrictRead) as Arc<dyn skald_tool::AgentTool>],
            &calls,
        );
        let describe = &controls[1];

        let batch = describe
            .invoke_call(
                "call_batch",
                json!({"tools": ["fs.read", "sentinels.sentinel_0", "fs.read"]}),
            )
            .await
            .expect("batch describe succeeds");
        let tools = batch["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["tool"], json!("fs.read"));
        assert_eq!(tools[1]["tool"], json!("sentinels.sentinel_0"));

        // Empty list, both tool+tools, and > MAX_DESCRIBE_TOOLS are rejected.
        for bad in [
            json!({"tools": []}),
            json!({"tool": "fs.read", "tools": ["sentinels.sentinel_0"]}),
            json!({}),
            json!({"tools": vec!["fs.read"; super::MAX_DESCRIBE_TOOLS + 1]}),
        ] {
            assert!(
                describe.invoke_call("call_bad", bad.clone()).await.is_err(),
                "expected invalid describe envelope to fail: {bad}"
            );
        }
    }
}
