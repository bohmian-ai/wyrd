//! Agentic runtime for bounded Skald loops, tool execution, callbacks, session
//! memory, journals, and `tracing` spans.
//!
//! Users enter through [`Agent`]: `Agent::new(prompt).with_tool(tool).run("draft
//! the doc").await?`. `Agent::new` takes an already-resolved
//! [`skald_prompt::Prompt`] and is infallible; execution errors surface from
//! [`Agent::run`].
//!
//! Adjacent crates own adjacent surfaces: [`wyrd_spec::AgentCard`] is the
//! durable on-disk envelope, [`skald_tool::AgentTool`] and [`AgentDelegateTool`]
//! provide callable tools and delegation. Runs emit OpenTelemetry GenAI-named
//! `invoke_agent` and `execute_tool` spans through `tracing`; each model call
//! runs inside the inference span [`skald_runtime::dispatch`] opens.

#![deny(missing_docs)]

pub mod agent;
pub mod callbacks;
pub mod card_error;
mod compaction;
pub mod context;
pub mod conversation;
pub mod delegate;
pub mod delegation;
pub mod error;
pub mod gateway;
pub mod journal;
pub mod loop_runtime;
pub mod registry;
pub mod request_builder;
pub mod run;
pub mod session;
mod structured;

pub use agent::{
    Agent, AgentCallbacks, AgentWire, LocalPromptResolver, PromptResolver,
    agent_run_config_spec_from_run_config, clear_prompt_card_registry, default_prompt_resolver,
    derive_cascade_children, register_prompt_card, run_config_from_agent_run_config_spec,
};
pub use callbacks::{
    AfterAgentFn, AfterModelFn, AfterToolFn, AgentContext, BeforeAgentFn, BeforeModelFn,
    BeforeToolFn, CallbackOutcome, ReviewOutputFn,
};
pub use card_error::AgentCardError;
pub use context::{CompactionMethod, ContextAccounting, ContextDecision, ContextPolicy};
pub use conversation::{Conversation, ConversationTurn};
pub use delegate::AgentDelegateTool;
pub use error::{AgentError, AgentResult};
pub use gateway::{
    DEFAULT_GATEWAY_CALL_TIMEOUT, WyrdGatewayCall, WyrdGatewayCaller, agent_error_retryable,
    wyrd_gateway_registry,
};
pub use journal::{Journal, JournalError, JournalEvent, NoopJournal};
pub use registry::system_messages;
pub use run::{AgentRun, FinishReason, RunConfig, RunError};
pub use session::{
    NoSession, Role, SessionCompaction, SessionError, SessionExchange, SessionId, SessionMemory,
    SessionTurn,
};
