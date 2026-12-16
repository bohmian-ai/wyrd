//! Hosted Agent session persistence and structured run journaling.
//!
//! [`HostedSessionStore`] persists Skald [`SessionTurn`] records and
//! [`skald_agent::SessionCompaction`] checkpoints through the authoritative
//! lease-fenced [`RunState`] (`bifrost.verification.execution_events`), with
//! zero local scratch files and zero blocking filesystem I/O.
//!
//! [`HostedJournal`] emits structured `tracing` events for every
//! [`JournalEvent`], including context accounting and compaction events,
//! without recording credentials or secret material.

use std::sync::Arc;

use async_trait::async_trait;
use skald_agent::{
    Journal, JournalError, JournalEvent, SessionError, SessionId, SessionMemory, SessionTurn,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;

use crate::verification::state::RunState;

/// Authoritative [`SessionMemory`] persisting hosted Agent turns and
/// compaction checkpoints through a lease-fenced [`RunState`].
///
/// Reads and writes delegate directly to [`RunState`], so recovered attempts
/// on any replica resume strictly from the accepted
/// `bifrost.verification.execution_events` revision with zero local scratch
/// files and zero filesystem I/O.
pub struct HostedSessionStore {
    /// Lease-fenced execution state backing this execution's Agent sessions.
    run_state: Arc<RunState>,
}

impl HostedSessionStore {
    /// Create a hosted session store backed by `run_state` for a queued
    /// execution.
    #[must_use]
    pub const fn for_run_state(run_state: Arc<RunState>) -> Self {
        Self { run_state }
    }
}

#[async_trait]
impl SessionMemory for HostedSessionStore {
    /// Load up to `limit` most recent [`SessionTurn`]s persisted for `session_id`.
    ///
    /// Returns an empty vector when `limit == 0` or no turns have been
    /// recorded yet.
    ///
    /// # Errors
    /// Returns [`SessionError::RecentFailed`] when decoding a stored turn from
    /// [`RunState`] fails.
    async fn recent(
        &self,
        session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let raw = self
            .run_state
            .agent_session_turns(session_id.as_str(), limit);
        let mut turns = Vec::with_capacity(raw.len());
        for value in raw {
            let turn: SessionTurn = serde_json::from_value(value)
                .map_err(|error| SessionError::RecentFailed(error.to_string()))?;
            turns.push(turn);
        }
        Ok(turns)
    }

    /// Append one [`SessionTurn`] (including any compaction checkpoint) for
    /// `session_id` into the backing [`RunState`].
    ///
    /// When `turn` carries a compaction checkpoint, superseded prior turns for
    /// `session_id` are pruned by [`RunState::record_agent_session_turn`] so
    /// retained state stays bounded.
    ///
    /// # Errors
    /// Returns [`SessionError::AppendFailed`] when serializing `turn` fails or
    /// the backing [`RunState`] writer has lost its lease.
    async fn append(&self, session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError> {
        let value = serde_json::to_value(&turn)
            .map_err(|error| SessionError::AppendFailed(error.to_string()))?;
        self.run_state
            .record_agent_session_turn(session_id.as_str(), value)
            .map_err(|error| SessionError::AppendFailed(error.to_string()))
    }
}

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
