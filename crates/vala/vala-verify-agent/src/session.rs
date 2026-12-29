//! A queued execution's Agent sessions, over the state its lifecycle owns.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use skald_agent::{
    BeforeModelFn, CallbackOutcome, SessionError, SessionId, SessionMemory, SessionTurn,
};
use wyrd_spec::error::WyrdError;

/// Why an Agent whose session is full stops.
const NO_TURN: &str = "the session can record no further turn";

/// The queued execution state [`QueuedSession`] keeps turns in, supplied by
/// the lifecycle, which stores each serialized turn without decoding it.
///
/// Both operations read or change memory and return: neither waits for
/// storage.
pub trait SessionState: Send + Sync + 'static {
    /// Whether how many turns a session records is limited; only then is
    /// [`Self::admits_turn`] asked.
    const LIMITED: bool = false;

    /// A copy of the latest compaction checkpoint turn recorded for
    /// `session_id`, whatever was recorded after it.
    fn checkpoint(&self, session_id: &str) -> Option<Value>;

    /// Whether the turn of another model call of `session_id` can still be
    /// recorded, asked before each call: one it cannot record is never made.
    fn admits_turn(&self, _session_id: &str) -> bool {
        true
    }

    /// Record `turn` for `session_id`; a turn carrying a compaction
    /// checkpoint replaces every earlier one.
    ///
    /// # Errors
    /// Returns a bounded reason when the state no longer accepts changes,
    /// such as after a lost lease.
    ///
    /// # Panics
    /// May panic outside a Tokio runtime, where a lifecycle cannot start
    /// persisting the change.
    fn record(&self, session_id: &str, turn: Value) -> Result<(), String>;
}

/// The session memory of an execution's Agents, which also stops an Agent
/// whose session can record no further turn.
pub trait AgentSession: SessionMemory {
    /// A hook ending the Agent loop of `session_id` before a model call
    /// whose turn could not be recorded; `None` when none ever is refused.
    fn turn_limit(self: Arc<Self>, _session_id: SessionId) -> Option<BeforeModelFn> {
        None
    }
}

/// Skald's session memory for the Agents of one queued execution.
///
/// A recovered attempt resumes from the last validated compaction alone.
/// What an abandoned attempt did after it is recorded but never replayed,
/// because the new attempt starts with an empty workspace.
pub struct QueuedSession<S> {
    /// The execution's state.
    state: Arc<S>,
}

impl<S: SessionState> QueuedSession<S> {
    /// The session memory over `state`.
    #[must_use]
    pub const fn new(state: Arc<S>) -> Self {
        Self { state }
    }
}

impl<S: SessionState> AgentSession for QueuedSession<S> {
    /// The state's own answer, asked before each call.
    fn turn_limit(self: Arc<Self>, session_id: SessionId) -> Option<BeforeModelFn> {
        S::LIMITED.then(|| -> BeforeModelFn {
            Arc::new(move |_, _| {
                if self.state.admits_turn(session_id.as_str()) {
                    CallbackOutcome::Continue
                } else {
                    CallbackOutcome::Abort(WyrdError::internal(NO_TURN))
                }
            })
        })
    }
}

#[async_trait]
impl<S: SessionState> SessionMemory for QueuedSession<S> {
    /// The latest compaction checkpoint of `session_id` as the only turn, or
    /// none before the first compaction or for a zero `limit`. Later
    /// exchanges are never returned, so no smaller `limit` hides the
    /// checkpoint behind them.
    ///
    /// # Errors
    /// Returns [`SessionError::RecentFailed`] when the recorded checkpoint is
    /// not a session turn.
    async fn recent(
        &self,
        session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.state
            .checkpoint(session_id.as_str())
            .map(serde_json::from_value)
            .transpose()
            .map(|turn| turn.into_iter().collect())
            .map_err(|error| SessionError::RecentFailed(error.to_string()))
    }

    /// Record `turn` in the execution's state. The loop calls the model
    /// right after a compaction, asking no hook again, so recording one also
    /// needs room for that call's turn.
    ///
    /// # Errors
    /// Returns [`SessionError::AppendFailed`] when `turn` does not serialize,
    /// the state refuses it, or a compaction leaves no room for the next.
    ///
    /// # Panics
    /// As [`SessionState::record`].
    async fn append(&self, session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError> {
        let compacted = turn.compaction.is_some();
        let turn = serde_json::to_value(&turn)
            .map_err(|error| SessionError::AppendFailed(error.to_string()))?;
        self.state
            .record(session_id.as_str(), turn)
            .map_err(SessionError::AppendFailed)?;
        if S::LIMITED && compacted && !self.state.admits_turn(session_id.as_str()) {
            return Err(SessionError::AppendFailed(NO_TURN.to_owned()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! What a recovered attempt replays.

    use std::sync::Mutex;

    use skald_agent::{
        CompactionMethod, ConversationTurn, Role, SessionCompaction, SessionExchange,
    };
    use skald_spec::{MessageNum, OpenAiChatMessage};
    use wyrd_spec::verification::state::ExecutionState;

    use super::*;

    /// The recorded execution state itself, without a lifecycle.
    struct Recorded(Mutex<ExecutionState>);

    impl SessionState for Recorded {
        /// The state's own checkpoint.
        ///
        /// # Panics
        /// Panics when the state is poisoned.
        fn checkpoint(&self, session_id: &str) -> Option<Value> {
            let state = self.0.lock().expect("state");
            state.agent_session_checkpoint(session_id).cloned()
        }

        /// Record in the state.
        ///
        /// # Errors
        /// Never fails.
        ///
        /// # Panics
        /// Panics when the state is poisoned.
        fn record(&self, session_id: &str, turn: Value) -> Result<(), String> {
            let mut state = self.0.lock().expect("state");
            state.record_agent_session_turn(session_id, turn);
            Ok(())
        }
    }

    /// A text turn of `role` saying `content`.
    fn text(role: Role, content: &str) -> SessionTurn {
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

    /// An assistant turn whose tool call `call` returned `result`.
    fn exchange(call: &str, result: &str) -> SessionTurn {
        SessionTurn {
            exchange: Some(SessionExchange {
                message: MessageNum::OpenAi(Box::new(OpenAiChatMessage {
                    role: "assistant".to_owned(),
                    ..OpenAiChatMessage::default()
                })),
                results: vec![SessionTurn {
                    call_id: Some(call.to_owned()),
                    ..text(Role::Tool, result)
                }],
            }),
            ..text(Role::Assistant, "")
        }
    }

    /// Exchanges are never replayed before a compaction, and after one the
    /// checkpoint alone is, even when a limit of one would reach only a
    /// later exchange.
    ///
    /// # Panics
    /// Panics when an exchange replays or the checkpoint is hidden.
    #[tokio::test]
    async fn only_the_compaction_checkpoint_is_replayed() {
        let state = Mutex::new(ExecutionState::default());
        let memory = QueuedSession::new(Arc::new(Recorded(state)));
        let session = SessionId::new("tenant:exec:step:inspect:-:-");
        for turn in [text(Role::User, "task"), exchange("before", "scratch")] {
            memory.append(&session, turn).await.expect("recorded");
        }
        let replayed = memory.recent(&session, 50).await.expect("read");
        assert_eq!(replayed, [], "nothing was compacted");

        let checkpoint = SessionTurn {
            compaction: Some(SessionCompaction {
                method: CompactionMethod::Summary,
                turns: vec![ConversationTurn::User {
                    content: "validated".to_owned(),
                }],
            }),
            ..text(Role::System, "")
        };
        for turn in [
            checkpoint.clone(),
            exchange("after-1", "scratch"),
            exchange("after-2", "scratch"),
        ] {
            memory.append(&session, turn).await.expect("recorded");
        }
        for limit in [1, 50] {
            let replayed = memory.recent(&session, limit).await.expect("read");
            assert_eq!(replayed, std::slice::from_ref(&checkpoint), "limit {limit}");
        }
        assert_eq!(memory.recent(&session, 0).await.expect("read"), []);
    }

    /// A state with room for one turn.
    #[derive(Default)]
    struct OneTurn(Mutex<u32>);

    impl SessionState for OneTurn {
        const LIMITED: bool = true;

        /// Holds none.
        fn checkpoint(&self, _session_id: &str) -> Option<Value> {
            None
        }

        /// Whether the turn is still free.
        ///
        /// # Panics
        /// Panics when the state is poisoned.
        fn admits_turn(&self, _session_id: &str) -> bool {
            *self.0.lock().expect("state") == 0
        }

        /// Count the turn.
        ///
        /// # Errors
        /// Never fails.
        ///
        /// # Panics
        /// Panics when the state is poisoned.
        fn record(&self, _session_id: &str, _turn: Value) -> Result<(), String> {
            *self.0.lock().expect("state") += 1;
            Ok(())
        }
    }

    /// A compaction that takes the last turn stops the loop there, since the
    /// model call after it could not be recorded; an exchange that does may
    /// be the last one and stands.
    ///
    /// # Panics
    /// Panics when the loop goes on after the compaction or stops after the
    /// exchange.
    #[tokio::test]
    async fn a_compaction_needs_room_for_the_call_it_precedes() {
        let session = SessionId::new("tenant:exec:step:inspect:-:-");
        let compaction = SessionTurn {
            compaction: Some(SessionCompaction {
                method: CompactionMethod::Summary,
                turns: Vec::new(),
            }),
            ..text(Role::System, "")
        };
        for (turn, stands) in [(exchange("last", "done"), true), (compaction, false)] {
            let memory = QueuedSession::new(Arc::new(OneTurn::default()));
            let recorded = memory.append(&session, turn).await;
            assert_eq!(recorded.is_ok(), stands, "{recorded:?}");
        }
    }
}
