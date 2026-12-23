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

use crate::state::RunState;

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
    /// Load the latest committed compaction checkpoint [`SessionTurn`]
    /// persisted for `session_id`, independent of any trailing uncompacted
    /// turns or `limit` (for any `limit >= 1`).
    ///
    /// Returns an empty vector when `limit == 0`, no turns have been recorded
    /// yet, or no validated compaction checkpoint has been committed. Trailing
    /// uncompacted exchanges recorded after a checkpoint are never returned so
    /// a fresh retry attempt (which starts with empty scratch and discarded
    /// prior-attempt publications) cannot replay failed-attempt tool exchanges,
    /// while a small `session_recent_limit` (such as `1`) cannot hide the
    /// validated continuation checkpoint behind trailing turns.
    ///
    /// # Errors
    /// Returns [`SessionError::RecentFailed`] when decoding the stored
    /// checkpoint turn from [`RunState`] fails.
    async fn recent(
        &self,
        session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(value) = self
            .run_state
            .latest_agent_session_checkpoint(session_id.as_str())
        else {
            return Ok(Vec::new());
        };
        let turn: SessionTurn = serde_json::from_value(value)
            .map_err(|error| SessionError::RecentFailed(error.to_string()))?;
        if turn.compaction.is_none() {
            return Ok(Vec::new());
        }
        Ok(vec![turn])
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use skald_agent::{
        CompactionMethod, ConversationTurn, Role, SessionCompaction, SessionExchange, SessionId,
        SessionMemory, SessionTurn,
    };
    use skald_spec::{MessageNum, OpenAiChatMessage};

    use super::HostedSessionStore;
    use crate::state::RunState;

    fn text_turn(role: Role, content: &str) -> SessionTurn {
        SessionTurn {
            role,
            content: content.to_owned(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: None,
            compaction: None,
        }
    }

    fn exchange_turn(call_id: &str, result_content: &str) -> SessionTurn {
        let message = MessageNum::OpenAi(Box::new(OpenAiChatMessage {
            role: "assistant".to_owned(),
            content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
            refusal: None,
            annotations: Vec::new(),
            audio: None,
        }));
        SessionTurn {
            role: Role::Assistant,
            content: String::new(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: Some(SessionExchange {
                message,
                results: vec![SessionTurn {
                    role: Role::Tool,
                    content: result_content.to_owned(),
                    call_id: Some(call_id.to_owned()),
                    media: Vec::new(),
                    failed: false,
                    exchange: None,
                    compaction: None,
                }],
            }),
            compaction: None,
        }
    }

    fn checkpoint_turn(summary: &str) -> SessionTurn {
        SessionTurn {
            role: Role::Assistant,
            content: summary.to_owned(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: None,
            compaction: Some(SessionCompaction {
                method: CompactionMethod::Summary,
                turns: vec![ConversationTurn::User {
                    content: summary.to_owned(),
                }],
            }),
        }
    }

    #[tokio::test]
    async fn recent_returns_only_validated_checkpoint_and_ignores_trailing_exchanges_and_small_limit()
     {
        let store = HostedSessionStore::for_run_state(Arc::new(RunState::in_memory_for_test()));
        let session_id = SessionId::new("tenant:exec:step:inspect:-:-");

        // Uncompacted exchanges from an aborted attempt are never replayed.
        store
            .append(&session_id, text_turn(Role::User, "initial prompt"))
            .await
            .expect("append user turn");
        store
            .append(&session_id, exchange_turn("call-pre", "scratch-pre"))
            .await
            .expect("append uncompacted exchange");
        assert!(
            store
                .recent(&session_id, 50)
                .await
                .expect("recent before checkpoint")
                .is_empty(),
            "uncompacted prior-attempt exchanges must not replay into a fresh workspace"
        );

        // Once compacted, trailing failed-attempt scratch exchanges after the
        // checkpoint must neither replay nor hide the checkpoint when limit == 1.
        let checkpoint = checkpoint_turn("validated-checkpoint-state");
        store
            .append(&session_id, checkpoint.clone())
            .await
            .expect("append compaction checkpoint");
        store
            .append(&session_id, exchange_turn("call-post-1", "scratch-post-1"))
            .await
            .expect("append trailing scratch exchange 1");
        store
            .append(&session_id, exchange_turn("call-post-2", "scratch-post-2"))
            .await
            .expect("append trailing scratch exchange 2");

        let resumed_large = store
            .recent(&session_id, 50)
            .await
            .expect("recent with large limit");
        assert_eq!(
            resumed_large,
            vec![checkpoint.clone()],
            "discarded trailing attempt exchanges after checkpoint must be excluded"
        );

        let resumed_one = store
            .recent(&session_id, 1)
            .await
            .expect("recent with limit = 1");
        assert_eq!(
            resumed_one,
            vec![checkpoint],
            "limit = 1 must still resolve the validated checkpoint behind trailing turns"
        );

        assert!(
            store
                .recent(&session_id, 0)
                .await
                .expect("recent with limit = 0")
                .is_empty(),
            "limit = 0 must return no turns"
        );
    }
}
