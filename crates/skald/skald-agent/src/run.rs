//! Runtime configuration and per-run output for the bounded tool loop.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use skald_spec::{ContextUsage, ProviderResponse, TokenUsage};
use wyrd_spec::{
    ContextOverflow, DEFAULT_COMPACT_AT_PERCENT, DEFAULT_CONTEXT_OVERFLOW,
    DEFAULT_MAX_CONTEXT_TOKENS, error::WyrdError,
};

use crate::conversation::Conversation;
use crate::error::{AgentError, AgentResult};

/// Serde default for [`RunConfig::max_context_tokens`].
const fn default_max_context_tokens() -> u64 {
    DEFAULT_MAX_CONTEXT_TOKENS
}

/// Serde default for [`RunConfig::context_overflow`].
const fn default_context_overflow() -> ContextOverflow {
    DEFAULT_CONTEXT_OVERFLOW
}

/// Serde default for [`RunConfig::compact_at_percent`].
const fn default_compact_at_percent() -> u8 {
    DEFAULT_COMPACT_AT_PERCENT
}

/// Configuration for the bounded tool loop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunConfig {
    /// Maximum loop iterations before [`crate::AgentError::MaxIterations`].
    pub max_iterations: u32,
    /// Maximum concurrent tool calls per model iteration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_concurrency_cap: Option<usize>,
    /// Maximum recent session turns to recall at run start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_recent_limit: Option<usize>,
    /// Overall run timeout. `None` disables timeout enforcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<std::time::Duration>,
    /// Maximum active context budget in tokens before overflow policy applies.
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: u64,
    /// Policy when active context approaches or exceeds `max_context_tokens`.
    #[serde(default = "default_context_overflow")]
    pub context_overflow: ContextOverflow,
    /// Percentage of `max_context_tokens` (`1..=100`) at which compaction triggers.
    #[serde(default = "default_compact_at_percent")]
    pub compact_at_percent: u8,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            max_iterations: 10,
            tool_concurrency_cap: Some(8),
            session_recent_limit: None,
            timeout: None,
            max_context_tokens: DEFAULT_MAX_CONTEXT_TOKENS,
            context_overflow: DEFAULT_CONTEXT_OVERFLOW,
            compact_at_percent: DEFAULT_COMPACT_AT_PERCENT,
        }
    }
}

impl RunConfig {
    /// Validate the runtime context-budget configuration.
    ///
    /// Rejects `max_context_tokens == 0` and `compact_at_percent` outside
    /// `1..=100`.
    ///
    /// # Errors
    /// Returns [`AgentError::InvalidArgument`] when any context-budget setting
    /// is invalid.
    pub fn validate(&self) -> AgentResult<()> {
        if self.max_context_tokens == 0 {
            return Err(AgentError::InvalidArgument {
                name: "run_config.max_context_tokens".to_owned(),
                detail: "must be greater than 0".to_owned(),
            });
        }
        if !(1..=100).contains(&self.compact_at_percent) {
            return Err(AgentError::InvalidArgument {
                name: "run_config.compact_at_percent".to_owned(),
                detail: format!("must be between 1 and 100, got {}", self.compact_at_percent),
            });
        }
        Ok(())
    }
}

/// Why an agent run terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// The model returned an assistant response with no tool calls.
    ModelStopped,
    /// The loop exhausted [`RunConfig::max_iterations`].
    MaxIterations,
    /// The run terminated because a callback returned `CallbackOutcome::Abort(...)`. The cause is available on `AgentRun.error`.
    CallbackAborted,
    /// Provider dispatch failed.
    ProviderError,
    /// Tool handling failed.
    ToolError,
    /// The configured timeout elapsed. Added in a later stage.
    Timeout,
}

/// One error recorded on a successful run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunError {
    /// One-based iteration where the error occurred.
    pub iteration: u32,
    /// Stable error code.
    pub code: String,
    /// Human-readable detail.
    pub detail: String,
}

/// Output of one successful `Agent::run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRun {
    /// Convenience projection of the final assistant text.
    pub output: String,
    /// Final native provider response, when the run reached one.
    #[serde(skip)]
    pub final_response: Option<Arc<ProviderResponse>>,
    /// Number of loop iterations executed (1-based).
    pub iterations: u32,
    /// Why the loop terminated.
    pub finish_reason: FinishReason,
    /// Full in-run conversation accumulator.
    pub conversation: Conversation,
    /// Structured terminal error for abort-shaped completions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WyrdError>,
    /// Errors recorded without aborting the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<RunError>,
    /// Parsed JSON object for prompts that declared a structured output schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Map<String, serde_json::Value>>,
    /// Most recent preflight context usage accounted for this run, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
    /// Cumulative actual provider-reported token usage spent on compaction calls,
    /// when any compaction call reported usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_usage: Option<TokenUsage>,
}

#[cfg(test)]
mod tests {
    use wyrd_spec::ContextOverflow;

    use super::RunConfig;

    /// `RunConfig::default` sets the expected context-budget defaults
    /// (`300_000` tokens / `compact` / `90%`) and `RunConfig::validate` rejects
    /// zero budgets and out-of-range trigger percentages.
    ///
    /// # Panics
    /// Panics if defaults or validation outcomes do not match the context-budget
    /// invariants.
    #[test]
    fn run_config_defaults_and_validation() {
        let defaults = RunConfig::default();
        assert_eq!(defaults.max_context_tokens, 300_000);
        assert_eq!(defaults.context_overflow, ContextOverflow::Compact);
        assert_eq!(defaults.compact_at_percent, 90);
        defaults.validate().expect("default run config is valid");

        let custom = RunConfig {
            max_context_tokens: 1,
            context_overflow: ContextOverflow::Stop,
            compact_at_percent: 100,
            ..Default::default()
        };
        custom.validate().expect("boundary values are valid");

        for (invalid, label) in [
            (
                RunConfig {
                    max_context_tokens: 0,
                    ..Default::default()
                },
                "zero max_context_tokens",
            ),
            (
                RunConfig {
                    compact_at_percent: 0,
                    ..Default::default()
                },
                "zero compact_at_percent",
            ),
            (
                RunConfig {
                    compact_at_percent: 101,
                    ..Default::default()
                },
                "compact_at_percent above 100",
            ),
        ] {
            let err = invalid.validate().expect_err(label);
            assert_eq!(err.code(), "SKALD_AGENT_422_INVALID_ARGUMENT", "{label}");
        }
    }
}
