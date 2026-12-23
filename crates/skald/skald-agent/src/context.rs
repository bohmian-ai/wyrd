//! Shared context-accounting owner for all Skald Agent loops.
//!
//! Owns [`ContextPolicy`], [`ContextAccounting`], budget/reserve validation,
//! compaction headroom reservation, trigger decisions, admission checks, and
//! post-compaction recount validation. Provider adapters supply only the
//! model- and representation-specific input token calculation; equal
//! [`ContextUsage`] values from any adapter produce identical decisions here.

use serde::{Deserialize, Serialize};
use skald_spec::{ContextUsage, DEFAULT_RESERVED_OUTPUT_TOKENS, TokenUsage};
use wyrd_spec::ContextOverflow;

use crate::error::{AgentError, AgentResult};
use crate::run::RunConfig;

/// Compaction strategy used to reduce active context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMethod {
    /// Provider-native compaction returning an opaque continuation representation.
    Native,
    /// Bounded same-model summary call with tools disabled.
    Summary,
}

impl CompactionMethod {
    /// Stable lowercase label for tracing and journal fields.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Summary => "summary",
        }
    }
}

/// Decision produced by [`ContextPolicy::decide`] for one prepared outgoing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextDecision {
    /// Request fits within budget and below the compaction trigger; dispatch as-is.
    Admit {
        /// Preflight context usage for the admitted request.
        usage: ContextUsage,
    },
    /// Request reached the effective compaction trigger or exceeded budget under
    /// [`ContextOverflow::Compact`]; compact before dispatching.
    Compact {
        /// Preflight context usage that triggered compaction.
        usage: ContextUsage,
        /// Effective token threshold that triggered compaction (incorporating headroom).
        effective_trigger_tokens: u64,
        /// Configured active context budget.
        max_context_tokens: u64,
    },
    /// Request exceeded `max_context_tokens` under [`ContextOverflow::Stop`];
    /// fail explicitly without compacting.
    Stop {
        /// Preflight context usage that overflowed the budget.
        usage: ContextUsage,
        /// Configured active context budget.
        max_context_tokens: u64,
    },
}

/// Shared context-budget policy applied uniformly across every Agent loop.
///
/// Fields are encapsulated behind validated constructors so invalid budgets,
/// out-of-range trigger percentages, impossible headroom, and non-zero headroom
/// under [`ContextOverflow::Stop`] are unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextPolicy {
    /// Maximum active context budget in tokens.
    max_context_tokens: u64,
    /// Policy when active context approaches or exceeds `max_context_tokens`.
    context_overflow: ContextOverflow,
    /// Percentage of `max_context_tokens` at which compaction triggers.
    compact_at_percent: u8,
    /// Minimum post-compaction headroom tokens required under `Compact`.
    compaction_headroom_tokens: u64,
}

impl ContextPolicy {
    /// Maximum active context budget in tokens.
    #[must_use]
    pub const fn max_context_tokens(&self) -> u64 {
        self.max_context_tokens
    }

    /// Policy when active context approaches or exceeds `max_context_tokens`.
    #[must_use]
    pub const fn context_overflow(&self) -> ContextOverflow {
        self.context_overflow
    }

    /// Nominal percentage of `max_context_tokens` (`1..=100`) at which compaction triggers.
    #[must_use]
    pub const fn compact_at_percent(&self) -> u8 {
        self.compact_at_percent
    }

    /// Safety headroom tokens reserved when `context_overflow` is [`ContextOverflow::Compact`].
    #[must_use]
    pub const fn compaction_headroom_tokens(&self) -> u64 {
        self.compaction_headroom_tokens
    }

    /// Construct a validated [`ContextPolicy`] from [`RunConfig`].
    ///
    /// Reserves 5% of `max_context_tokens` (capped at
    /// [`DEFAULT_RESERVED_OUTPUT_TOKENS`]) as compaction headroom when
    /// `context_overflow` is [`ContextOverflow::Compact`], and `0` when
    /// `context_overflow` is [`ContextOverflow::Stop`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when `config.validate()` fails.
    pub fn from_run_config(config: &RunConfig) -> AgentResult<Self> {
        config.validate()?;
        let compaction_headroom_tokens =
            default_compaction_headroom(config.max_context_tokens, config.context_overflow);
        Ok(Self {
            max_context_tokens: config.max_context_tokens,
            context_overflow: config.context_overflow,
            compact_at_percent: config.compact_at_percent,
            compaction_headroom_tokens,
        })
    }

    /// Override the compaction headroom reservation for this policy.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when `headroom_tokens >= max_context_tokens`
    /// or when `headroom_tokens > 0` under [`ContextOverflow::Stop`].
    pub fn with_headroom(mut self, headroom_tokens: u64) -> AgentResult<Self> {
        if self.context_overflow == ContextOverflow::Stop && headroom_tokens > 0 {
            return Err(AgentError::InvalidArgument {
                name: "compaction_headroom_tokens".to_owned(),
                detail: "compaction_headroom_tokens must be 0 when context_overflow is stop"
                    .to_owned(),
            });
        }
        if headroom_tokens >= self.max_context_tokens {
            return Err(AgentError::InvalidArgument {
                name: "compaction_headroom_tokens".to_owned(),
                detail: format!(
                    "compaction_headroom_tokens ({headroom_tokens}) must be less than max_context_tokens ({})",
                    self.max_context_tokens
                ),
            });
        }
        self.compaction_headroom_tokens = headroom_tokens;
        Ok(self)
    }

    /// Nominal trigger threshold computed from `max_context_tokens * compact_at_percent / 100`.
    #[must_use]
    pub const fn nominal_trigger_tokens(&self) -> u64 {
        self.max_context_tokens
            .saturating_mul(self.compact_at_percent as u64)
            / 100
    }

    /// Effective compaction trigger incorporating safe compaction headroom.
    ///
    /// Under [`ContextOverflow::Compact`], compacts earlier than
    /// [`Self::nominal_trigger_tokens`] whenever
    /// `max_context_tokens - compaction_headroom_tokens` is lower.
    /// Under [`ContextOverflow::Stop`], returns `max_context_tokens`.
    #[must_use]
    pub const fn effective_trigger_tokens(&self) -> u64 {
        match self.context_overflow {
            ContextOverflow::Stop => self.max_context_tokens,
            ContextOverflow::Compact => {
                let nominal = self.nominal_trigger_tokens();
                let headroom_bound = self
                    .max_context_tokens
                    .saturating_sub(self.compaction_headroom_tokens);
                if nominal < headroom_bound {
                    nominal
                } else {
                    headroom_bound
                }
            }
        }
    }

    /// Validate that `reserved_output_tokens` (plus compaction headroom when
    /// compacting) leaves room for input within `max_context_tokens`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when `reserved_output_tokens >= max_context_tokens`
    /// or, under [`ContextOverflow::Compact`], when
    /// `reserved_output_tokens + compaction_headroom_tokens >= max_context_tokens`.
    pub fn validate_reserves(&self, agent: &str, reserved_output_tokens: u64) -> AgentResult<()> {
        if reserved_output_tokens >= self.max_context_tokens {
            return Err(AgentError::InvalidArgument {
                name: "reserved_output_tokens".to_owned(),
                detail: format!(
                    "agent '{agent}' reserved_output_tokens ({reserved_output_tokens}) must be less than max_context_tokens ({})",
                    self.max_context_tokens
                ),
            });
        }
        if self.context_overflow == ContextOverflow::Compact {
            let required = reserved_output_tokens.saturating_add(self.compaction_headroom_tokens);
            if required >= self.max_context_tokens {
                return Err(AgentError::InvalidArgument {
                    name: "reserved_output_tokens".to_owned(),
                    detail: format!(
                        "agent '{agent}' reserved_output_tokens ({reserved_output_tokens}) + compaction_headroom_tokens ({}) must be less than max_context_tokens ({})",
                        self.compaction_headroom_tokens, self.max_context_tokens
                    ),
                });
            }
        }
        Ok(())
    }

    /// Evaluate preflight [`ContextUsage`] against this policy.
    ///
    /// Equal [`ContextUsage`] values always produce identical decisions,
    /// regardless of which provider adapter calculated `input_tokens`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when the request's reserved
    /// output budget is impossible for `max_context_tokens`.
    pub fn decide(&self, agent: &str, usage: ContextUsage) -> AgentResult<ContextDecision> {
        self.validate_reserves(agent, usage.reserved_output_tokens)?;
        let total = usage.total_tokens();
        match self.context_overflow {
            ContextOverflow::Stop => {
                if total > self.max_context_tokens {
                    Ok(ContextDecision::Stop {
                        usage,
                        max_context_tokens: self.max_context_tokens,
                    })
                } else {
                    Ok(ContextDecision::Admit { usage })
                }
            }
            ContextOverflow::Compact => {
                let effective_trigger_tokens = self.effective_trigger_tokens();
                if total > self.max_context_tokens || total >= effective_trigger_tokens {
                    Ok(ContextDecision::Compact {
                        usage,
                        effective_trigger_tokens,
                        max_context_tokens: self.max_context_tokens,
                    })
                } else {
                    Ok(ContextDecision::Admit { usage })
                }
            }
        }
    }
}

/// Invocation-scoped context-accounting state owned by one Agent run.
///
/// Tracks the validated [`ContextPolicy`], the latest preflight [`ContextUsage`],
/// the count of committed compactions, and cumulative provider-reported
/// [`TokenUsage`] spent on compaction calls (including failed or rejected ones).
#[derive(Debug, Clone)]
pub struct ContextAccounting {
    /// Validated context budget and overflow policy for this invocation.
    policy: ContextPolicy,
    /// Most recent preflight context usage recorded for this invocation.
    current_usage: Option<ContextUsage>,
    /// Number of committed compactions performed during this invocation.
    compaction_count: u32,
    /// Cumulative provider-reported token usage spent on compaction calls.
    compaction_usage: Option<TokenUsage>,
}

impl ContextAccounting {
    /// Create invocation accounting state from `config`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when `config` fails validation.
    pub fn new(config: &RunConfig) -> AgentResult<Self> {
        Ok(Self {
            policy: ContextPolicy::from_run_config(config)?,
            current_usage: None,
            compaction_count: 0,
            compaction_usage: None,
        })
    }

    /// Returns the validated [`ContextPolicy`] governing this run.
    #[must_use]
    pub const fn policy(&self) -> &ContextPolicy {
        &self.policy
    }

    /// Returns the most recent preflight [`ContextUsage`], if accounted.
    #[must_use]
    pub const fn current_usage(&self) -> Option<ContextUsage> {
        self.current_usage
    }

    /// Returns the number of committed compactions during this run.
    #[must_use]
    pub const fn compaction_count(&self) -> u32 {
        self.compaction_count
    }

    /// Returns cumulative provider-reported token usage from compaction calls,
    /// when any compaction call reported usage.
    #[must_use]
    pub fn compaction_usage(&self) -> Option<TokenUsage> {
        self.compaction_usage.clone()
    }

    /// Accumulates actual provider-reported token usage from a compaction call
    /// (native or summary), even if the compaction ultimately fails or is rejected.
    pub fn record_compaction_usage(&mut self, usage: &TokenUsage) {
        let totals = self
            .compaction_usage
            .get_or_insert_with(TokenUsage::default);
        totals.input_tokens = totals.input_tokens.saturating_add(usage.input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(usage.output_tokens);
        totals.cache_creation_input_tokens = totals
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        totals.cache_read_input_tokens = totals
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        totals.reasoning_tokens = totals
            .reasoning_tokens
            .saturating_add(usage.reasoning_tokens);
    }

    /// Evaluate preflight [`ContextUsage`] for a prepared normal outgoing request
    /// and update invocation state.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when the request's reserved
    /// output budget is impossible for `max_context_tokens`.
    pub fn evaluate_preflight(
        &mut self,
        agent: &str,
        usage: ContextUsage,
    ) -> AgentResult<ContextDecision> {
        let decision = self.policy.decide(agent, usage)?;
        self.current_usage = Some(usage);
        Ok(decision)
    }

    /// Validate preflight [`ContextUsage`] for a fallback summary compaction
    /// request before dispatching it to the provider.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextCompactionFailed`] when the summary
    /// request's `input_tokens + reserved_output_tokens` exceeds
    /// `max_context_tokens` or its reserved output leaves no room for input.
    pub fn admit_summary_request(&self, agent: &str, usage: ContextUsage) -> AgentResult<()> {
        let max_context_tokens = self.policy.max_context_tokens;
        if usage.reserved_output_tokens >= max_context_tokens {
            return Err(AgentError::ContextCompactionFailed {
                agent: agent.to_owned(),
                detail: format!(
                    "summary compaction reserved_output_tokens ({}) must be less than max_context_tokens ({max_context_tokens})",
                    usage.reserved_output_tokens
                ),
            });
        }
        let total = usage.total_tokens();
        if total > max_context_tokens {
            return Err(AgentError::ContextCompactionFailed {
                agent: agent.to_owned(),
                detail: format!(
                    "summary compaction request ({total} tokens: {} input + {} reserved output) exceeds max_context_tokens ({max_context_tokens})",
                    usage.input_tokens, usage.reserved_output_tokens
                ),
            });
        }
        Ok(())
    }

    /// Validate a recounted post-compaction [`ContextUsage`] before committing
    /// the replacement conversation.
    ///
    /// Commits `after` as the current usage and increments `compaction_count`
    /// only when the rebuilt request fits within `max_context_tokens` and
    /// strictly reduces both `input_tokens` and `total_tokens()` relative to
    /// the pre-compaction usage.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when the rebuilt request's
    /// reserved output budget is impossible, and
    /// [`AgentError::ContextCompactionFailed`] when the recounted request still
    /// exceeds `max_context_tokens` or fails to strictly reduce context size.
    pub fn validate_compacted(&mut self, agent: &str, after: ContextUsage) -> AgentResult<()> {
        if after.reserved_output_tokens >= self.policy.max_context_tokens {
            return Err(AgentError::InvalidArgument {
                name: "reserved_output_tokens".to_owned(),
                detail: format!(
                    "agent '{agent}' post-compaction reserved_output_tokens ({}) must be less than max_context_tokens ({})",
                    after.reserved_output_tokens, self.policy.max_context_tokens
                ),
            });
        }
        let total = after.total_tokens();
        if total > self.policy.max_context_tokens {
            return Err(AgentError::ContextCompactionFailed {
                agent: agent.to_owned(),
                detail: format!(
                    "recounted request after compaction ({total} tokens: {} input + {} reserved output) still exceeds max_context_tokens ({})",
                    after.input_tokens,
                    after.reserved_output_tokens,
                    self.policy.max_context_tokens
                ),
            });
        }
        if let Some(before) = self.current_usage
            && (after.input_tokens >= before.input_tokens || total >= before.total_tokens())
        {
            return Err(AgentError::ContextCompactionFailed {
                agent: agent.to_owned(),
                detail: format!(
                    "compaction was ineffective: recounted request ({total} tokens: {} input + {} reserved output) did not strictly reduce pre-compaction usage ({} tokens: {} input + {} reserved output)",
                    after.input_tokens,
                    after.reserved_output_tokens,
                    before.total_tokens(),
                    before.input_tokens,
                    before.reserved_output_tokens
                ),
            });
        }
        self.current_usage = Some(after);
        self.compaction_count = self.compaction_count.saturating_add(1);
        Ok(())
    }
}

/// Deterministic compaction headroom reservation: 5% of `max_context_tokens`
/// capped at [`DEFAULT_RESERVED_OUTPUT_TOKENS`] when compacting, or `0` under
/// [`ContextOverflow::Stop`].
const fn default_compaction_headroom(
    max_context_tokens: u64,
    context_overflow: ContextOverflow,
) -> u64 {
    match context_overflow {
        ContextOverflow::Stop => 0,
        ContextOverflow::Compact => {
            if max_context_tokens <= 1 {
                return 0;
            }
            let five_percent = max_context_tokens / 20;
            let bounded = if five_percent == 0 { 1 } else { five_percent };
            if bounded < DEFAULT_RESERVED_OUTPUT_TOKENS {
                bounded
            } else {
                DEFAULT_RESERVED_OUTPUT_TOKENS
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use skald_spec::{AccountingMethod, ContextUsage, InputTokenCount, TokenUsage};
    use wyrd_spec::ContextOverflow;

    use super::{CompactionMethod, ContextAccounting, ContextDecision, ContextPolicy};
    use crate::run::RunConfig;

    /// Default `ContextPolicy` derived from `RunConfig::default` uses the
    /// expected budget, overflow mode, trigger percentage, and headroom.
    #[test]
    fn default_policy_matches_expected_defaults() {
        let policy = ContextPolicy::from_run_config(&RunConfig::default())
            .expect("default RunConfig produces a valid policy");
        assert_eq!(policy.max_context_tokens(), 300_000);
        assert_eq!(policy.context_overflow(), ContextOverflow::Compact);
        assert_eq!(policy.compact_at_percent(), 90);
        assert_eq!(policy.nominal_trigger_tokens(), 270_000);
        assert_eq!(policy.compaction_headroom_tokens(), 4_096);
        assert_eq!(policy.effective_trigger_tokens(), 270_000);
    }

    /// Equal `ContextUsage` values from different adapters produce identical
    /// admission/compaction decisions.
    #[test]
    fn equal_context_usage_from_different_adapters_produces_identical_decisions() {
        let policy = ContextPolicy::from_run_config(&RunConfig {
            max_context_tokens: 10_000,
            context_overflow: ContextOverflow::Compact,
            compact_at_percent: 90,
            ..Default::default()
        })
        .expect("valid policy");

        let from_exact_adapter = ContextUsage::new(
            InputTokenCount {
                input_tokens: 8_500,
                accounting_method: AccountingMethod::Exact,
            },
            500,
        );
        let from_conservative_adapter = ContextUsage::new(
            InputTokenCount {
                input_tokens: 8_500,
                accounting_method: AccountingMethod::Conservative,
            },
            500,
        );

        assert_eq!(
            from_exact_adapter.total_tokens(),
            from_conservative_adapter.total_tokens()
        );
        let d1 = policy.decide("a", from_exact_adapter).expect("decision 1");
        let d2 = policy
            .decide("a", from_conservative_adapter)
            .expect("decision 2");
        assert!(matches!(
            d1,
            ContextDecision::Compact {
                effective_trigger_tokens: 9_000,
                max_context_tokens: 10_000,
                ..
            }
        ));
        assert!(matches!(
            d2,
            ContextDecision::Compact {
                effective_trigger_tokens: 9_000,
                max_context_tokens: 10_000,
                ..
            }
        ));
    }

    /// Compaction triggers earlier than the nominal percentage when reserving
    /// safe compaction headroom requires it.
    #[test]
    fn compacts_earlier_than_nominal_trigger_when_safe_headroom_requires_it() {
        // 99% of 300_000 is 297_000, but 4_096 headroom caps the trigger at 295_904.
        let policy = ContextPolicy::from_run_config(&RunConfig {
            max_context_tokens: 300_000,
            context_overflow: ContextOverflow::Compact,
            compact_at_percent: 99,
            ..Default::default()
        })
        .expect("valid policy");

        assert_eq!(policy.nominal_trigger_tokens(), 297_000);
        assert_eq!(policy.effective_trigger_tokens(), 295_904);

        let below_headroom = ContextUsage::new(
            InputTokenCount {
                input_tokens: 291_807,
                accounting_method: AccountingMethod::Conservative,
            },
            4_096,
        );
        assert_eq!(below_headroom.total_tokens(), 295_903);
        assert!(matches!(
            policy.decide("a", below_headroom).expect("decision"),
            ContextDecision::Admit { .. }
        ));

        let at_headroom = ContextUsage::new(
            InputTokenCount {
                input_tokens: 291_808,
                accounting_method: AccountingMethod::Conservative,
            },
            4_096,
        );
        assert_eq!(at_headroom.total_tokens(), 295_904);
        assert!(matches!(
            policy.decide("a", at_headroom).expect("decision"),
            ContextDecision::Compact {
                effective_trigger_tokens: 295_904,
                ..
            }
        ));
    }

    /// Impossible reserved-output or headroom configurations fail validation.
    #[test]
    fn impossible_reserves_are_rejected_explicitly() {
        let compact_policy = ContextPolicy::from_run_config(&RunConfig {
            max_context_tokens: 1_000,
            context_overflow: ContextOverflow::Compact,
            compact_at_percent: 90,
            ..Default::default()
        })
        .expect("valid policy");
        assert_eq!(compact_policy.compaction_headroom_tokens(), 50);

        // reserved_output == max_context_tokens
        let err = compact_policy
            .decide(
                "agent",
                ContextUsage {
                    input_tokens: 10,
                    reserved_output_tokens: 1_000,
                    accounting_method: AccountingMethod::Exact,
                },
            )
            .expect_err("reserved == budget must fail");
        assert_eq!(err.code(), "SKALD_AGENT_422_INVALID_ARGUMENT");

        // reserved_output + headroom >= max_context_tokens (950 + 50 == 1000)
        let err = compact_policy
            .decide(
                "agent",
                ContextUsage {
                    input_tokens: 10,
                    reserved_output_tokens: 950,
                    accounting_method: AccountingMethod::Exact,
                },
            )
            .expect_err("reserved + headroom >= budget must fail");
        assert_eq!(err.code(), "SKALD_AGENT_422_INVALID_ARGUMENT");

        // Stop mode has 0 headroom, so 950 < 1000 is allowed, while 1000 is rejected.
        let stop_policy = ContextPolicy::from_run_config(&RunConfig {
            max_context_tokens: 1_000,
            context_overflow: ContextOverflow::Stop,
            compact_at_percent: 90,
            ..Default::default()
        })
        .expect("valid stop policy");
        assert_eq!(stop_policy.compaction_headroom_tokens(), 0);
        assert!(matches!(
            stop_policy
                .decide(
                    "agent",
                    ContextUsage {
                        input_tokens: 40,
                        reserved_output_tokens: 950,
                        accounting_method: AccountingMethod::Exact,
                    }
                )
                .expect("fits under stop"),
            ContextDecision::Admit { .. }
        ));
        assert!(matches!(
            stop_policy
                .decide(
                    "agent",
                    ContextUsage {
                        input_tokens: 51,
                        reserved_output_tokens: 950,
                        accounting_method: AccountingMethod::Exact,
                    }
                )
                .expect("overflows under stop"),
            ContextDecision::Stop {
                max_context_tokens: 1_000,
                ..
            }
        ));
    }

    /// `ContextAccounting` tracks preflight usage, rejects over-budget or
    /// non-reducing recounts, preserves recorded compaction token usage, and
    /// commits effective compactions.
    #[test]
    fn accounting_tracks_current_usage_compaction_recount_and_token_usage() {
        let mut accounting = ContextAccounting::new(&RunConfig {
            max_context_tokens: 1_000,
            context_overflow: ContextOverflow::Compact,
            compact_at_percent: 80,
            ..Default::default()
        })
        .expect("valid accounting");
        assert_eq!(accounting.current_usage(), None);
        assert_eq!(accounting.compaction_count(), 0);
        assert_eq!(accounting.compaction_usage(), None);

        let before = ContextUsage {
            input_tokens: 750,
            reserved_output_tokens: 100,
            accounting_method: AccountingMethod::Conservative,
        };
        let decision = accounting
            .evaluate_preflight("agent", before)
            .expect("preflight evaluates");
        assert!(matches!(decision, ContextDecision::Compact { .. }));
        assert_eq!(accounting.current_usage(), Some(before));

        accounting.record_compaction_usage(&TokenUsage {
            input_tokens: 600,
            output_tokens: 120,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 50,
            reasoning_tokens: 10,
        });

        // Ineffective compaction that still exceeds max_context_tokens is rejected
        // without incrementing compaction_count or overwriting current_usage.
        let still_over = ContextUsage {
            input_tokens: 950,
            reserved_output_tokens: 100,
            accounting_method: AccountingMethod::Conservative,
        };
        let err = accounting
            .validate_compacted("agent", still_over)
            .expect_err("over-budget recount must fail");
        assert_eq!(err.code(), "SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED");
        assert_eq!(accounting.compaction_count(), 0);
        assert_eq!(accounting.current_usage(), Some(before));

        // Compaction usage remained recorded even though that attempt failed.
        let recorded = accounting
            .compaction_usage()
            .expect("compaction usage recorded");
        assert_eq!(recorded.input_tokens, 600);
        assert_eq!(recorded.output_tokens, 120);

        // Ineffective compaction that still fits <= max_context_tokens but fails
        // to strictly reduce input_tokens and total_tokens is also rejected.
        for non_reducing in [
            ContextUsage {
                input_tokens: 750,
                reserved_output_tokens: 100,
                accounting_method: AccountingMethod::Conservative,
            },
            ContextUsage {
                input_tokens: 800,
                reserved_output_tokens: 100,
                accounting_method: AccountingMethod::Conservative,
            },
        ] {
            let err = accounting
                .validate_compacted("agent", non_reducing)
                .expect_err("non-reducing compaction must fail even when <= max_context_tokens");
            assert_eq!(err.code(), "SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED");
            assert_eq!(accounting.compaction_count(), 0);
            assert_eq!(accounting.current_usage(), Some(before));
        }

        // Effective compaction commits and updates current_usage + compaction_count.
        let after = ContextUsage {
            input_tokens: 300,
            reserved_output_tokens: 100,
            accounting_method: AccountingMethod::Conservative,
        };
        accounting
            .validate_compacted("agent", after)
            .expect("fitting recount commits");
        assert_eq!(accounting.compaction_count(), 1);
        assert_eq!(accounting.current_usage(), Some(after));
        assert_eq!(CompactionMethod::Native.as_str(), "native");
        assert_eq!(CompactionMethod::Summary.as_str(), "summary");
    }
}
