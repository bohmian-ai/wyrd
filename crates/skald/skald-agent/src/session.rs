//! Session memory trait and no-op default for agent runs.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use skald_spec::wire::openai_chat::OpenAiMessageContent;
use skald_spec::wire::openai_responses::{OpenAiResponseContentPart, OpenAiResponseItem};
use skald_spec::{
    AnthropicContentBlock, AnthropicMessage, GoogleContent, GooglePart, MessageNum,
    OpenAiChatMessage, ProviderName, ProviderRequest,
};

use crate::context::CompactionMethod;
use crate::conversation::ConversationTurn;

/// Durable identifier for a session memory stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl SessionId {
    /// Creates a session id from a string-like value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrows the raw session id string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Role of one session turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// System instruction turn.
    System,
    /// User input turn.
    User,
    /// Assistant output turn.
    Assistant,
    /// Tool output turn.
    Tool,
}

/// Persistable session turn: text, for a tool turn any media it returned
/// and whether its call failed, and for an assistant turn that calls tools
/// the whole exchange.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionTurn {
    /// Role for this turn.
    pub role: Role,
    /// Text content for this turn.
    pub content: String,
    /// Tool call id for `Role::Tool` turns.
    pub call_id: Option<String>,
    /// Media a `Role::Tool` turn returned, replayed to the model with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<skald_spec::MediaRef>,
    /// Whether a `Role::Tool` turn's call failed, replayed to the model as
    /// the result's error status. Absent in a stored turn means it succeeded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// The tool calls of a `Role::Assistant` turn with their results, kept
    /// in this one turn so a single append stores the exchange whole.
    /// `None` for a text-only turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange: Option<SessionExchange>,
    /// Compacted continuation checkpoint replacing earlier turns when this
    /// session is resumed. `None` for ordinary turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<SessionCompaction>,
}

/// Persisted compacted continuation checkpoint stored inside a [`SessionTurn`].
///
/// When a session-bound run resumes and encounters one or more compaction
/// checkpoints in its recent session turns, it restores the latest checkpoint's
/// `turns` and replays only turns appended after it, preventing replay of
/// superseded history or completed side-effecting tool calls.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionCompaction {
    /// Compaction strategy that produced this checkpoint (`native` or `summary`).
    pub method: CompactionMethod,
    /// Replacement conversation turns active immediately after compaction.
    pub turns: Vec<ConversationTurn>,
}

/// One assistant turn's tool calls and the result of each.
///
/// A provider accepts a call only with its result and a result only with
/// its call, so the two are stored and replayed together.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionExchange {
    /// The provider-native assistant message that made the calls.
    pub message: MessageNum,
    /// One `Role::Tool` turn per call, in call order, failed calls included.
    pub results: Vec<SessionTurn>,
}

/// Session memory backend contract for agent runs.
#[async_trait]
pub trait SessionMemory: Send + Sync {
    /// Fetches recent turns once at run start to seed the conversation.
    async fn recent(
        &self,
        session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError>;

    /// Appends a successful turn to the session stream.
    async fn append(&self, session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError>;
}

/// Default session backend that drops all reads and writes.
pub struct NoSession;

#[async_trait]
impl SessionMemory for NoSession {
    async fn recent(
        &self,
        _session_id: &SessionId,
        _limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        Ok(Vec::new())
    }

    async fn append(
        &self,
        _session_id: &SessionId,
        _turn: SessionTurn,
    ) -> Result<(), SessionError> {
        Ok(())
    }
}

/// Session memory backend failures.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Recent-turn lookup failed.
    #[error("session recent fetch failed: {0}")]
    RecentFailed(String),
    /// Turn append failed.
    #[error("session append failed: {0}")]
    AppendFailed(String),
}

/// Convert a session turn to a conversation turn in the native dialect of the
/// agent's `request` for `Role::Assistant`: an OpenAI Responses request gets
/// a Responses output message, other requests their provider's message shape.
/// A turn's [`SessionExchange`] is not converted here: the caller replays
/// its message and results as separate conversation turns.
///
/// Use this in preference to the `From` impl inside `seed_session_recent`.
/// The `From` impl falls back to the OpenAI Chat wire format for
/// `Role::Assistant` and is only safe for OpenAI Chat agents.
pub(crate) fn session_turn_to_conversation_turn(
    turn: SessionTurn,
    request: &ProviderRequest,
) -> ConversationTurn {
    match turn.role {
        Role::System => ConversationTurn::System {
            content: turn.content,
        },
        Role::User => ConversationTurn::User {
            content: turn.content,
        },
        Role::Assistant if matches!(request, ProviderRequest::OpenAiResponses(_)) => {
            ConversationTurn::Assistant {
                message: MessageNum::OpenAiResponses(vec![OpenAiResponseItem::Message {
                    role: "assistant".to_owned(),
                    content: vec![OpenAiResponseContentPart::OutputText { text: turn.content }],
                }]),
            }
        }
        Role::Assistant => {
            let message = match request.provider() {
                ProviderName::Anthropic => MessageNum::Anthropic(AnthropicMessage {
                    role: "assistant".to_owned(),
                    content: vec![AnthropicContentBlock::Text {
                        text: turn.content,
                        cache_control: None,
                        citations: None,
                    }],
                }),
                ProviderName::Google | ProviderName::Vertex => MessageNum::Gemini(GoogleContent {
                    role: "model".to_owned(),
                    parts: vec![GooglePart::Text { text: turn.content }],
                }),
                // `run_with` refuses a request that cannot drive the loop
                // before seeding, so a non-chat dialect never reaches here;
                // the OpenAI Chat fallback only keeps the match total.
                ProviderName::OpenAi | ProviderName::Jev | ProviderName::Custom(_) => {
                    MessageNum::OpenAi(Box::new(OpenAiChatMessage {
                        role: "assistant".to_owned(),
                        content: Some(OpenAiMessageContent::Text(turn.content)),
                        ..Default::default()
                    }))
                }
            };
            ConversationTurn::Assistant { message }
        }
        Role::Tool => ConversationTurn::ToolResult {
            call_id: turn.call_id.unwrap_or_default(),
            ok: !turn.failed,
            content: serde_json::Value::String(turn.content),
            media: turn.media,
        },
    }
}

impl From<SessionTurn> for ConversationTurn {
    /// Converts a session turn to a conversation turn.
    ///
    /// For `Role::Assistant` this always produces `MessageNum::OpenAi`. Use
    /// `session_turn_to_conversation_turn` when the provider is known to get
    /// the correct wire format for Anthropic or Gemini agents.
    fn from(turn: SessionTurn) -> Self {
        match turn.role {
            Role::System => Self::System {
                content: turn.content,
            },
            Role::User => Self::User {
                content: turn.content,
            },
            Role::Assistant => Self::Assistant {
                message: MessageNum::OpenAi(Box::new(OpenAiChatMessage {
                    role: "assistant".to_owned(),
                    content: Some(OpenAiMessageContent::Text(turn.content)),
                    ..Default::default()
                })),
            },
            Role::Tool => Self::ToolResult {
                call_id: turn.call_id.unwrap_or_default(),
                ok: !turn.failed,
                content: serde_json::Value::String(turn.content),
                media: Vec::new(),
            },
        }
    }
}
