//! Structured run journaling of hosted Agents.

use async_trait::async_trait;
use skald_agent::{Journal, JournalError, JournalEvent};
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;

/// Structured tracing [`Journal`] for hosted Agent executions.
///
/// Records Agent lifecycle, context accounting, and compaction events with
/// tenant and execution correlation fields while never emitting credentials or
/// secret material.
pub struct HostedJournal {
    /// Tenant owning the hosted execution.
    tenant: DataTenantId,
    /// Queued execution ID, when the run belongs to a durable execution.
    execution_id: Option<ExecutionId>,
}

impl HostedJournal {
    /// Create a hosted journal tagged with `tenant` and optional `execution_id`.
    #[must_use]
    pub const fn new(tenant: DataTenantId, execution_id: Option<ExecutionId>) -> Self {
        Self {
            tenant,
            execution_id,
        }
    }
}

#[async_trait]
impl Journal for HostedJournal {
    /// Record `event` to structured tracing without blocking or failing the run.
    ///
    /// # Errors
    /// Never fails.
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        match event {
            JournalEvent::AgentStart {
                agent_id,
                session_id,
                ..
            } => {
                tracing::debug!(
                    tenant = %self.tenant,
                    execution_id = self.execution_id.as_ref().map(tracing::field::display),
                    %agent_id,
                    session_id = session_id.as_deref().unwrap_or(""),
                    "hosted agent started"
                );
            }
            JournalEvent::ContextAccounted {
                iteration,
                usage,
                max_context_tokens,
                effective_trigger_tokens,
            } => {
                tracing::debug!(
                    tenant = %self.tenant,
                    execution_id = self.execution_id.as_ref().map(tracing::field::display),
                    iteration,
                    total_tokens = usage.total_tokens(),
                    max_context_tokens,
                    effective_trigger_tokens,
                    "hosted agent context accounted"
                );
            }
            JournalEvent::ContextCompacted {
                iteration,
                method,
                before,
                after,
                compaction_usage,
                ..
            } => {
                tracing::info!(
                    tenant = %self.tenant,
                    execution_id = self.execution_id.as_ref().map(tracing::field::display),
                    iteration,
                    ?method,
                    before_tokens = before.total_tokens(),
                    after_tokens = after.total_tokens(),
                    compaction_input_tokens = compaction_usage.as_ref().map_or(0, |u| u.input_tokens),
                    compaction_output_tokens = compaction_usage.as_ref().map_or(0, |u| u.output_tokens),
                    "hosted agent context compacted"
                );
            }
            JournalEvent::AgentFinish {
                finish_reason,
                iterations,
                ..
            } => {
                tracing::debug!(
                    tenant = %self.tenant,
                    execution_id = self.execution_id.as_ref().map(tracing::field::display),
                    ?finish_reason,
                    iterations,
                    "hosted agent finished"
                );
            }
            JournalEvent::AgentError { code, .. } => {
                tracing::warn!(
                    tenant = %self.tenant,
                    execution_id = self.execution_id.as_ref().map(tracing::field::display),
                    %code,
                    "hosted agent errored"
                );
            }
            JournalEvent::Iteration { .. }
            | JournalEvent::ModelCall { .. }
            | JournalEvent::ModelResult { .. }
            | JournalEvent::ToolCall { .. }
            | JournalEvent::ToolResult { .. } => {}
        }
        Ok(())
    }
}
