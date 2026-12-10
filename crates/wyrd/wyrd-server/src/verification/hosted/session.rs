//! Hosted Agent session persistence and structured run journaling.
//!
//! [`HostedSessionStore`] persists Skald [`SessionTurn`] records and
//! [`skald_agent::SessionCompaction`] checkpoints under the hosted blocks'
//! scratch directory as append-only JSON-lines files keyed by a SHA-256 digest
//! of the [`SessionId`], so recovered attempts of a logical step or check
//! resume from the latest persisted compaction checkpoint across restarts
//! without adding any PostgreSQL accounting table.
//!
//! [`HostedJournal`] emits structured `tracing` events for every
//! [`JournalEvent`], including context accounting and compaction events,
//! without recording credentials or secret material.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use skald_agent::{
    Journal, JournalError, JournalEvent, SessionError, SessionId, SessionMemory, SessionTurn,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;

/// File-backed [`SessionMemory`] persisting hosted Agent turns and compaction
/// checkpoints under a dedicated directory.
///
/// Each session maps to its own append-only `<sha256>.jsonl` file so unrelated
/// tenants and executions never contend on a shared lock. Filesystem I/O runs
/// on Tokio's blocking pool via [`tokio::task::spawn_blocking`] with no lock
/// held across any await point.
pub struct HostedSessionStore {
    /// Root directory storing one `<sha256>.jsonl` file per session ID.
    root: PathBuf,
}

impl HostedSessionStore {
    /// Create a hosted session store rooted at `root`.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Return the root directory holding persisted session files.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Derive the safe, portable file path for `session_id` under [`Self::root`].
    fn path_for(&self, session_id: &SessionId) -> PathBuf {
        let digest = Sha256::digest(session_id.as_str().as_bytes());
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        self.root.join(format!("{hex}.jsonl"))
    }
}

#[async_trait]
impl SessionMemory for HostedSessionStore {
    /// Load up to `limit` most recent [`SessionTurn`]s persisted for `session_id`.
    ///
    /// Returns an empty vector when `limit == 0` or no session file exists yet.
    /// Only the trailing `limit` non-empty lines are deserialized.
    ///
    /// # Errors
    /// Returns [`SessionError::RecentFailed`] when reading or decoding the
    /// session file fails.
    async fn recent(
        &self,
        session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let path = self.path_for(session_id);
        tokio::task::spawn_blocking(move || {
            let content = match std::fs::read_to_string(&path) {
                Ok(content) => content,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => return Err(SessionError::RecentFailed(error.to_string())),
            };
            let lines: Vec<&str> = content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let start = lines.len().saturating_sub(limit);
            let mut turns = Vec::with_capacity(lines.len() - start);
            for line in &lines[start..] {
                let turn: SessionTurn = serde_json::from_str(line)
                    .map_err(|error| SessionError::RecentFailed(error.to_string()))?;
                turns.push(turn);
            }
            Ok(turns)
        })
        .await
        .map_err(|error| SessionError::RecentFailed(error.to_string()))?
    }

    /// Append one [`SessionTurn`] (including any compaction checkpoint) to
    /// `session_id`'s JSON-lines file.
    ///
    /// # Errors
    /// Returns [`SessionError::AppendFailed`] when serializing `turn` or
    /// writing it to disk fails.
    async fn append(&self, session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError> {
        let mut line = serde_json::to_string(&turn)
            .map_err(|error| SessionError::AppendFailed(error.to_string()))?;
        line.push('\n');

        let root = self.root.clone();
        let path = self.path_for(session_id);
        tokio::task::spawn_blocking(move || {
            let open = |target: &Path| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(target)
            };
            let mut file = match open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir_all(&root)
                        .map_err(|err| SessionError::AppendFailed(err.to_string()))?;
                    open(&path).map_err(|err| SessionError::AppendFailed(err.to_string()))?
                }
                Err(error) => return Err(SessionError::AppendFailed(error.to_string())),
            };
            file.write_all(line.as_bytes())
                .map_err(|error| SessionError::AppendFailed(error.to_string()))
        })
        .await
        .map_err(|error| SessionError::AppendFailed(error.to_string()))?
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
