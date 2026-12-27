//! Execution-local dispatch: which operation runs each block.
//!
//! [`Dispatcher`] is the one router of an execution's blocks, for direct and
//! queued executions alike. It is built over exactly one [`ExecutionScope`],
//! the host's operations bound to that execution's accepted authority,
//! evidence and workspaces, and never outlives or shares it, so interleaved
//! executions cannot reach each other's. The graph itself judges `assert`,
//! `trace` and `drift` checks; nothing here creates a resource for them.
//! [`Publisher`] routes what a step's tools publish into the same execution.

mod publication;
#[cfg(test)]
pub(crate) mod tests;

pub use publication::{PublicationHost, PublicationSource, PublishCall, Publisher};

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use tokio::time::Instant;
use vala_verify_agent::{AgentExecutor, AgentResources, CodeVerdict, PreparedSchemas};
use vala_verify_eval::{
    ActionExecutor, ActionOutput, BlockCall, BlockClock, BlockError, CallInput, CallValue,
    CheckExecutor, CheckOutput, DriftChecks, EffectBound, EvidenceReader, TraceSource,
    VerificationGraph,
};
use wyrd_spec::card::verifier::{Action, Check, CodeCall, CodeCheck};
use wyrd_spec::verification::execution::{CallProvenance, InputDeclaration};

/// Most steps or checks one execution runs at once.
// ponytail: fixed per-execution fan-out; the host's Python and workspace
// pools bound process capacity, so make this a host limit only if needed.
const STEP_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(4).expect("4 is non-zero");

/// One execution's operations, supplied by its host.
///
/// Every operation is already bound to the execution's accepted caller and
/// takes the host's own permission checks, limits and shared capacity when
/// it is called, never before. The scope decides nothing about which
/// operation a block needs. Its [`TraceSource`] reads traces as the same
/// caller.
pub trait ExecutionScope: TraceSource + 'static {
    /// The accepted source of a pull request execution.
    type PullRequest: Send + Sync;

    /// The execution's pinned evidence, which the graph admits before any
    /// block runs and checks citations against.
    fn evidence(&self) -> Arc<dyn EvidenceReader>;

    /// The most the action `call` may record, which this scope enforces;
    /// `None` when it guarantees no maximum, so a queued execution whose
    /// history is limited refuses to run it.
    fn action_bound(&self, _call: &BlockCall<'_, Action>) -> Option<EffectBound> {
        None
    }

    /// As [`Self::action_bound`] for the Agent or code check `call`.
    fn check_bound(&self, _call: &BlockCall<'_, Check>) -> Option<EffectBound> {
        None
    }

    /// The schema preparation Agent and code checks share.
    fn schemas(&self) -> &Arc<PreparedSchemas>;

    /// The resources of the execution's Agent blocks, asked for once, when
    /// the first one runs.
    fn agent(self: &Arc<Self>) -> AgentResources;

    /// The accepted pull request source, or `None` for an execution not
    /// admitted from a pull request.
    fn pull_request(&self) -> Option<&Self::PullRequest>;

    /// Extract the accepted pull request `source`.
    ///
    /// # Errors
    /// Returns the acquisition's or extraction's [`BlockError`].
    fn extract_pull_request(
        &self,
        source: &Self::PullRequest,
    ) -> impl Future<Output = Result<ActionOutput, BlockError>> + Send;

    /// Extract the pinned `evidence`.
    ///
    /// # Errors
    /// Returns the read's or extraction's [`BlockError`].
    fn extract(
        &self,
        evidence: &InputDeclaration,
    ) -> impl Future<Output = Result<ActionOutput, BlockError>> + Send;

    /// Run `call` over its bound `inputs` by `deadline`, returning its raw
    /// answer and what ran. An action's output and a check's Verdict both
    /// come from this one operation.
    ///
    /// # Errors
    /// Returns the source's, sandbox's or program's [`BlockError`].
    fn run_code(
        &self,
        call: &CodeCall,
        inputs: &BTreeMap<String, CallInput>,
        deadline: Instant,
    ) -> impl Future<Output = Result<(Value, CallProvenance), BlockError>> + Send;
}

/// Routes one execution's blocks to its [`ExecutionScope`]'s operations.
pub struct Dispatcher<S> {
    /// The execution's operations.
    scope: Arc<S>,
    /// Runs `agent` actions and checks; built on the first one.
    agent: OnceLock<AgentExecutor>,
}

impl<S: ExecutionScope> Dispatcher<S> {
    /// The graph of one execution over `scope`.
    ///
    /// Its `drift` checks judge the pre-scored `drift`, every block's run
    /// interval is recorded on `clock`, and `defer_unlanded_traces` stops the
    /// attempt on a trace that has not landed, so a queue can retry it
    /// ([`VerificationGraph::with_unlanded_traces_deferred`]).
    pub fn graph(
        scope: Arc<S>,
        drift: DriftChecks,
        clock: BlockClock,
        defer_unlanded_traces: bool,
    ) -> VerificationGraph {
        let evidence = scope.evidence();
        let dispatcher = Arc::new(Self {
            scope: Arc::clone(&scope),
            agent: OnceLock::new(),
        });
        let graph = VerificationGraph::new(
            Arc::clone(&dispatcher) as Arc<dyn ActionExecutor>,
            dispatcher,
            scope,
            STEP_CONCURRENCY,
        )
        .with_drift(drift)
        .with_evidence(evidence)
        .with_clock(clock);
        if defer_unlanded_traces {
            graph.with_unlanded_traces_deferred()
        } else {
            graph
        }
    }

    /// The execution's Agent executor, built once on first use.
    fn agent(&self) -> &AgentExecutor {
        self.agent.get_or_init(|| {
            AgentExecutor::hosted(self.scope.agent(), Arc::clone(self.scope.schemas()))
        })
    }

    /// Extract the accepted pull request source.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] before any acquisition when the
    /// execution was not admitted from a pull request, and the scope's
    /// errors.
    async fn pull_request(&self) -> Result<ActionOutput, BlockError> {
        let source = self.scope.pull_request().ok_or_else(|| {
            terminal(
                "the pull_request extractor reads only a queued pull request execution's \
                 accepted source",
            )
        })?;
        self.scope.extract_pull_request(source).await
    }

    /// Run a code check: its declared format resolves before any code runs,
    /// and its answer decodes through the conversion Agent checks use.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an invalid format or an answer it
    /// refuses, and the scope's errors.
    async fn code_check(
        &self,
        check: &CodeCheck,
        inputs: &BTreeMap<String, CallInput>,
        deadline: Instant,
    ) -> Result<CheckOutput, BlockError> {
        let format = CodeVerdict::declared(check)?;
        let (answer, provenance) = self.scope.run_code(&check.call, inputs, deadline).await?;
        Ok(CheckOutput {
            verdict: format.decode(self.scope.schemas(), answer)?,
            actual: None,
            detail: None,
            provenance: Some(provenance),
            consumed: std::collections::BTreeSet::new(),
        })
    }
}

#[async_trait]
impl<S: ExecutionScope> ActionExecutor for Dispatcher<S> {
    /// The scope's bound.
    fn bound(&self, call: &BlockCall<'_, Action>) -> Option<EffectBound> {
        self.scope.action_bound(call)
    }

    /// Run `call` with the operation of its action kind, refused once
    /// pressure cancels the execution; see [`cancellable`].
    ///
    /// # Errors
    /// Returns the operation's [`BlockError`], [`BlockError::Terminal`] for
    /// an approval, a missing pull request source or an extraction of
    /// anything but media evidence, and [`BlockError::Busy`] once pressure
    /// cancels the execution.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        cancellable(async {
            match call.block {
                Action::Extract {
                    extractor: Some(_), ..
                } => self.pull_request().await,
                Action::Extract { .. } => match call.inputs.get("from").map(|from| &from.value) {
                    Some(CallValue::Evidence(evidence)) => self.scope.extract(evidence).await,
                    _ => Err(terminal("extract reads only media evidence")),
                },
                Action::Agent(_) => ActionExecutor::execute(self.agent(), call).await,
                Action::Code(code) => {
                    let (output, provenance) = self
                        .scope
                        .run_code(code, &call.inputs, call.deadline)
                        .await?;
                    Ok(ActionOutput {
                        output: output.into(),
                        provenance: Some(provenance),
                    })
                }
                Action::Approval { .. } => Err(terminal(
                    "an approval is decided by a person, never executed",
                )),
            }
        })
        .await
    }
}

#[async_trait]
impl<S: ExecutionScope> CheckExecutor for Dispatcher<S> {
    /// The scope's bound.
    fn bound(&self, call: &BlockCall<'_, Check>) -> Option<EffectBound> {
        self.scope.check_bound(call)
    }

    /// Run a `code` or `agent` check, refused once pressure cancels the
    /// execution; see [`cancellable`].
    ///
    /// # Errors
    /// Returns the operation's [`BlockError`], [`BlockError::Terminal`] for a
    /// check the graph judges itself, and [`BlockError::Busy`] once pressure
    /// cancels the execution.
    async fn execute(&self, call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        cancellable(async {
            match call.block {
                Check::Code(check) => self.code_check(check, &call.inputs, call.deadline).await,
                Check::Agent(_) => CheckExecutor::execute(self.agent(), call).await,
                Check::Assert { .. } | Check::Trace(_) | Check::Drift(_) => {
                    Err(terminal("the graph judges native checks itself"))
                }
            }
        })
        .await
    }
}

/// Run one block of the current execution, refused as
/// [`BlockError::Busy`] once process pressure cancels the execution.
///
/// The refusal comes from inside the graph, so the graph settles the
/// cancelled attempt as a capacity refusal, releasing its recorded
/// attempt, rather than having the attempt dropped mid-call and later
/// recovered as an interrupted one. A block that starts after the
/// cancellation is never polled. Outside a cancellable
/// [`Operation`](wyrd_runtime::resources::Operation), `block` runs
/// unwatched.
///
/// # Errors
/// Returns `block`'s error, or [`BlockError::Busy`] once pressure cancels
/// the execution.
pub async fn cancellable<T>(
    block: impl Future<Output = Result<T, BlockError>>,
) -> Result<T, BlockError> {
    let Some(victim) = wyrd_runtime::resources::Operation::current_cancellation() else {
        return block.await;
    };
    tokio::select! {
        biased;
        () = victim.cancelled() => Err(BlockError::Busy {
            reason: "process memory pressure cancelled the execution".to_owned(),
        }),
        ran = block => ran,
    }
}

/// A terminal refusal giving `reason`.
fn terminal(reason: &str) -> BlockError {
    BlockError::Terminal {
        reason: reason.to_owned(),
    }
}
