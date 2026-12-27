//! A compacted Agent invocation resumed by a later claim, over the real
//! graph, live state and session adapter.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vala_verify_agent::{
    AgentResources, AgentTool, AgentToolset, ProviderError, ProviderResponse, ToolError,
    ToolLimits, ToolRegistry, ToolSession, WyrdGatewayCall, WyrdGatewayCaller,
};
use vala_verify_eval::{BlockError, CallInput, VerificationGraph};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::agent::{BuiltinTool, McpSelection};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{Producer, StepStatus};
use wyrd_spec::verification::state::ExecutionState;

use super::{MemoryScope, agent, run, verifier};
use crate::engine::tests::{MemoryCheckpoints, MemoryRecording};
use crate::state::tests::{claim, fresh, row};
use crate::state::{RunState, StateRow};

/// Most tool requests one logical invocation may make.
const MAX_CALLS: u32 = 3;

/// One claim of a queued execution: its live state and the model and tool
/// its Agent reaches, which record what arrives.
pub(super) struct Claim {
    /// The claim's live state.
    run: Arc<RunState<MemoryRecording>>,
    /// The storage the claim's revisions reach.
    storage: Arc<MemoryCheckpoints>,
    /// The assistant messages the model answers with, in order; once spent,
    /// a model call never returns.
    replies: Mutex<VecDeque<Value>>,
    /// Every model request received, serialized.
    requests: Mutex<Vec<String>>,
    /// Notified when a model call finds no reply left.
    stalled: Notify,
    /// The attempt each tool session was opened for.
    attempts: Mutex<Vec<u32>>,
    /// Tool runs that reached the resource.
    reads: Arc<AtomicUsize>,
}

impl Claim {
    /// A shared scope holding a claim of `tenant`'s execution `row` resuming
    /// `accepted`, whose model answers with `replies`.
    fn shared_scope(
        tenant: DataTenantId,
        row: StateRow,
        accepted: (i64, ExecutionState),
        replies: impl IntoIterator<Item = Value>,
    ) -> Arc<MemoryScope> {
        let (run, storage) = claim(tenant, row, accepted, CancellationToken::new());
        storage.release.add_permits(Semaphore::MAX_PERMITS);
        Arc::new(MemoryScope {
            claim: Some(Arc::new(Self {
                run: Arc::new(run),
                storage,
                replies: Mutex::new(replies.into_iter().collect()),
                requests: Mutex::default(),
                stalled: Notify::new(),
                attempts: Mutex::default(),
                reads: Arc::default(),
            })),
            ..MemoryScope::default()
        })
    }

    /// `resources` with the claim's model, tool and the sessions of its live
    /// state.
    pub(super) fn supply(self: &Arc<Self>, resources: AgentResources) -> AgentResources {
        AgentResources {
            toolset: Arc::clone(self) as Arc<dyn AgentToolset>,
            gateway: Arc::clone(self) as Arc<dyn WyrdGatewayCaller>,
            session: Some(self.run.agent_session()),
            ..resources
        }
    }

    /// `graph` resuming from the claim's live state and recording into it.
    ///
    /// # Panics
    /// Never: its recording limits no memory.
    pub(super) fn restore(
        &self,
        graph: VerificationGraph,
    ) -> VerificationGraph<RunState<MemoryRecording>> {
        self.run.restore(graph).expect("no memory is limited")
    }
}

#[async_trait]
impl WyrdGatewayCaller for Claim {
    /// Record the request and answer with the next reply, or stall.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when a lock is poisoned or a reply is not a chat message.
    async fn call(
        &self,
        call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<ProviderResponse, ProviderError> {
        let request = serde_json::to_string(call.request).expect("a request serializes");
        self.requests.lock().expect("requests").push(request);
        let reply = self.replies.lock().expect("replies").pop_front();
        let Some(message) = reply else {
            self.stalled.notify_one();
            return std::future::pending().await;
        };
        Ok(completion(&message))
    }
}

/// The provider response carrying the assistant `message`.
///
/// # Panics
/// Panics when it is not a chat message.
pub(crate) fn completion(message: &Value) -> ProviderResponse {
    let reason = if message.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    serde_json::from_value(json!({
        "id": "answer", "object": "chat.completion", "created": 0, "model": "gpt-4o",
        "choices": [{"index": 0, "finish_reason": reason, "message": message}]
    }))
    .expect("a chat completion")
}

/// A tool session holding only `tool`, for [`MAX_CALLS`] requests.
///
/// # Panics
/// Panics when the tool does not register.
pub(crate) fn session(tool: Arc<dyn AgentTool>) -> ToolSession {
    let registry = ToolRegistry::new();
    registry.register(tool).expect("one tool registers");
    let limits = ToolLimits {
        max_result_bytes: 1 << 16,
        max_argument_bytes: 1 << 16,
        max_calls: MAX_CALLS,
    };
    ToolSession::new(registry, limits, Box::new(()))
}

#[async_trait]
impl AgentToolset for Claim {
    /// Record the attempt and open a session of [`Echo`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when no attempt is named or a lock is poisoned.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[McpSelection],
        producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let attempt = producer.expect("a step attempt").attempt;
        self.attempts.lock().expect("attempts").push(attempt);
        Ok(session(Arc::new(Echo(Arc::clone(&self.reads)))))
    }
}

/// An `fs.read` returning its own arguments, counting its runs.
struct Echo(Arc<AtomicUsize>);

#[async_trait]
impl AgentTool for Echo {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::FsRead.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "read a file"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Count the run and return `args`.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(args)
    }
}

/// An assistant message calling `fs.read` on `text`.
pub(crate) fn read(text: &str) -> Value {
    request(BuiltinTool::FsRead, text)
}

/// An assistant message calling `tool` on `text`.
pub(crate) fn request(tool: BuiltinTool, text: &str) -> Value {
    let arguments = json!({"tool": tool.as_str(), "arguments": {"text": text}}).to_string();
    json!({"role": "assistant", "tool_calls": [{"id": "call", "type": "function",
        "function": {"name": "wyrd_tool", "arguments": arguments}}]})
}

/// A claim interrupted after its Agent compacted, then read once more,
/// leaves a later claim holding only the stored revision the accepted
/// continuation, the next attempt, and the tool requests not yet spent.
///
/// The first claim spends two of three requests and stops inside a model
/// call. The second therefore opens attempt 2, sends the summary without
/// either read, even with a session limit of one turn, runs one more read,
/// and is refused the next.
///
/// # Panics
/// Panics when the resumed model sees other history, the attempt or the
/// remaining requests differ, or either claim does not settle in time.
#[tokio::test]
async fn a_resumed_agent_keeps_its_compaction_attempt_and_remaining_calls() {
    let mut inspect = agent(&["fs.read"]);
    inspect["workspace"] = json!({"/inputs/claim.json": "inputs.claim"});
    inspect["agent"]["prompt"]["settings"] = json!({"max_output_tokens": 64});
    inspect["agent"]["run_config"] = json!({
        "max_context_tokens": 8000, "compact_at_percent": 50, "session_recent_limit": 1,
    });
    let steps = json!([{"id": "inspect", "action": inspect, "retries": 1}]);
    let present = json!({"kind": "assert", "path": "inputs.claim", "operator": "is_not_null"});
    let spec = verifier(&steps, &[present]);
    let (tenant, row) = (DataTenantId::new_v7(), row());

    let summary = json!({"role": "assistant", "content": "FINDING-A was read."});
    let replies = [read(&"superseded ".repeat(1000)), summary, read("trailing")];
    let first = Claim::shared_scope(tenant, row.clone(), fresh(), replies);
    let interrupted = first.claim.as_ref().expect("a claim");
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            judged = run(&first, Arc::clone(&spec), "x") => panic!("not interrupted: {judged:?}"),
            () = interrupted.stalled.notified() => {}
        }
        interrupted.run.persisted().await.expect("persisted");
    })
    .await
    .expect("the first claim stalls and persists");
    assert_eq!(interrupted.reads.load(Ordering::SeqCst), 2);
    let sent = interrupted.requests.lock().expect("requests").pop();
    assert!(sent.expect("the stalled request").contains("trailing"));
    let stored = interrupted.storage.accepted().pop();
    drop(first);

    let accepted = vala_verify_history::restore(stored).expect("the revision restores");
    let next = Claim::shared_scope(tenant, row, accepted, [read("third"), read("fourth")]);
    let judged = run(&next, spec, "x").await;
    let resumed = next.claim.as_ref().expect("a claim");
    let requests = resumed.requests.lock().expect("requests").clone();
    assert!(requests[0].contains("FINDING-A was read."), "{requests:?}");
    for replayed in ["superseded", "trailing"] {
        assert!(!requests[0].contains(replayed), "{requests:?}");
    }
    assert_eq!(*resumed.attempts.lock().expect("attempts"), [2]);
    assert_eq!(resumed.reads.load(Ordering::SeqCst), 1, "one call was left");
    let step = &judged.steps[0];
    assert_eq!((step.status, step.attempts), (StepStatus::Failed, 2));
    let reason = step.reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED"),
        "{reason}"
    );
}
