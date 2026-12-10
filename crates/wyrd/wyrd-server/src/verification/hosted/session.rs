//! Hosted Agent session persistence and structured run journaling.
//!
//! [`HostedSessionStore`] persists Skald [`SessionTurn`] records and
//! [`skald_agent::SessionCompaction`] checkpoints through the authoritative
//! lease-fenced [`RunState`] (`bifrost.verification.execution_events`) for
//! queued executions, or an execution-scoped in-memory map for direct
//! (non-queued) executions, with zero local scratch files and zero blocking
//! filesystem I/O.
//!
//! [`HostedJournal`] emits structured `tracing` events for every
//! [`JournalEvent`], including context accounting and compaction events,
//! without recording credentials or secret material.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use skald_agent::{
    Journal, JournalError, JournalEvent, SessionError, SessionId, SessionMemory, SessionTurn,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;

use crate::verification::state::RunState;

/// Storage backend backing one [`HostedSessionStore`].
enum SessionBackend {
    /// Lease-fenced execution state backed by `bifrost.verification.execution_events`.
    RunState(Arc<RunState>),
    /// Execution-scoped in-memory history for direct (non-queued) executions.
    InMemory(Mutex<HashMap<String, Vec<SessionTurn>>>),
}

/// Authoritative [`SessionMemory`] persisting hosted Agent turns and
/// compaction checkpoints without local scratch files.
///
/// Queued executions delegate reads and writes directly to their lease-fenced
/// [`RunState`], so recovered attempts on any replica resume strictly from the
/// accepted `bifrost.verification.execution_events` revision. Direct
/// executions use an execution-scoped in-memory map with no filesystem I/O.
pub struct HostedSessionStore {
    /// Backing store for this execution's Agent session turns.
    backend: SessionBackend,
}

impl HostedSessionStore {
    /// Create a hosted session store backed by `run_state` for a queued
    /// execution.
    #[must_use]
    pub const fn for_run_state(run_state: Arc<RunState>) -> Self {
        Self {
            backend: SessionBackend::RunState(run_state),
        }
    }

    /// Create an execution-scoped in-memory hosted session store for direct
    /// (non-queued) executions.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            backend: SessionBackend::InMemory(Mutex::new(HashMap::new())),
        }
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
        match &self.backend {
            SessionBackend::RunState(run_state) => {
                let raw = run_state.agent_session_turns(session_id.as_str());
                let start = raw.len().saturating_sub(limit);
                let mut turns = Vec::with_capacity(raw.len() - start);
                for value in raw.into_iter().skip(start) {
                    let turn: SessionTurn = serde_json::from_value(value)
                        .map_err(|error| SessionError::RecentFailed(error.to_string()))?;
                    turns.push(turn);
                }
                Ok(turns)
            }
            SessionBackend::InMemory(map) => {
                let guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(turns) = guard.get(session_id.as_str()) else {
                    return Ok(Vec::new());
                };
                let start = turns.len().saturating_sub(limit);
                Ok(turns[start..].to_vec())
            }
        }
    }

    /// Append one [`SessionTurn`] (including any compaction checkpoint) for
    /// `session_id`.
    ///
    /// When `turn` carries a compaction checkpoint, superseded prior turns for
    /// `session_id` are pruned so retained state stays bounded.
    ///
    /// # Errors
    /// Returns [`SessionError::AppendFailed`] when serializing `turn` fails or
    /// the backing [`RunState`] writer has lost its lease.
    async fn append(&self, session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError> {
        match &self.backend {
            SessionBackend::RunState(run_state) => {
                let value = serde_json::to_value(&turn)
                    .map_err(|error| SessionError::AppendFailed(error.to_string()))?;
                run_state
                    .record_agent_session_turn(session_id.as_str(), value)
                    .map_err(|error| SessionError::AppendFailed(error.to_string()))
            }
            SessionBackend::InMemory(map) => {
                let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                let turns = guard.entry(session_id.as_str().to_owned()).or_default();
                if turn.compaction.is_some() {
                    turns.clear();
                }
                turns.push(turn);
                Ok(())
            }
        }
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
