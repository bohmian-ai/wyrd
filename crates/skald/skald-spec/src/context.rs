//! Shared context-accounting data types and provider-native compaction results.
//!
//! Policy decisions (budget thresholds, compaction triggers, headroom, and
//! recounting) belong in `skald-agent`. This module defines only the normalized
//! accounting atoms, explicit unsupported-accounting errors, and native
//! compaction continuation carriers shared across Skald crates.

use serde::{Deserialize, Serialize};

use crate::message::MessageNum;
use crate::wire::common::TokenUsage;

/// Default reserved output-token budget used when a supported request dialect
/// leaves its max-output field unset.
pub const DEFAULT_RESERVED_OUTPUT_TOKENS: u64 = 4096;

/// Method used to compute the input-token cost of a prepared provider request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccountingMethod {
    /// Exact count from a provider-native counting endpoint or model tokenizer.
    Exact,
    /// Explicit conservative upper bound over the prepared wire representation.
    Conservative,
}

/// Adapter-calculated input token count for one prepared provider request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct InputTokenCount {
    /// Calculated input tokens for the prepared outgoing request.
    pub input_tokens: u64,
    /// Whether `input_tokens` is exact or an explicit conservative bound.
    pub accounting_method: AccountingMethod,
}

/// Normalized preflight context usage for one prepared provider request.
///
/// Combines an adapter's [`InputTokenCount`] with the request's reserved output
/// token budget. Budget comparisons, trigger decisions, headroom, and recounting
/// live in `skald-agent`'s shared accounting owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ContextUsage {
    /// Calculated input tokens for the prepared outgoing request.
    pub input_tokens: u64,
    /// Output tokens reserved for the model's reply.
    pub reserved_output_tokens: u64,
    /// Whether `input_tokens` is exact or an explicit conservative bound.
    pub accounting_method: AccountingMethod,
}

impl ContextUsage {
    /// Combines an adapter's [`InputTokenCount`] with `reserved_output_tokens`.
    #[must_use]
    pub const fn new(input: InputTokenCount, reserved_output_tokens: u64) -> Self {
        Self {
            input_tokens: input.input_tokens,
            reserved_output_tokens,
            accounting_method: input.accounting_method,
        }
    }

    /// Total projected tokens (`input_tokens + reserved_output_tokens`), saturating on overflow.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.reserved_output_tokens)
    }
}

/// Failure returned when a prepared provider request cannot be accounted for
/// with an exact count or an explicit conservative bound.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ContextAccountingError {
    /// The request dialect or one of its media/content shapes has no supported
    /// exact or conservative token bound.
    #[error("context accounting unsupported for {dialect}: {reason}")]
    Unsupported {
        /// Wire dialect label, such as `raw_v1` or `open_ai_embeddings`.
        dialect: String,
        /// Specific reason a hard bound cannot be established.
        reason: String,
    },
}

impl ContextAccountingError {
    /// Constructs an unsupported-accounting error for `dialect` with `reason`.
    #[must_use]
    pub fn unsupported(dialect: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Unsupported {
            dialect: dialect.into(),
            reason: reason.into(),
        }
    }

    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported { .. } => "SKALD_SPEC_422_CONTEXT_ACCOUNTING_UNSUPPORTED",
        }
    }
}

/// Result of a provider-native context compaction call.
///
/// Carries the provider-returned opaque continuation representation to replay
/// verbatim on subsequent turns, along with optional provider-reported token
/// usage so the shared loop charges compaction against execution allowances.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeCompactionResult {
    /// Provider-native continuation messages or items to replay verbatim.
    pub continuation: Vec<MessageNum>,
    /// Actual provider-reported token usage for the compaction call, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        AccountingMethod, ContextAccountingError, ContextUsage, InputTokenCount,
        NativeCompactionResult,
    };
    use crate::wire::anthropic_messages::AnthropicContentBlock;
    use crate::wire::openai_responses::{
        OpenAiResponseItem, OpenAiResponsesCompactRequest, OpenAiResponsesCompactResponse,
    };
    use crate::{MessageNum, TokenUsage};

    /// Accounting atoms serialize with `snake_case` methods and preserve totals.
    #[test]
    fn context_usage_and_accounting_method_round_trip() {
        let count = InputTokenCount {
            input_tokens: 1200,
            accounting_method: AccountingMethod::Conservative,
        };
        let usage = ContextUsage::new(count, 4096);
        assert_eq!(usage.total_tokens(), 5296);

        let encoded = serde_json::to_value(usage).expect("ContextUsage encodes");
        assert_eq!(
            encoded,
            json!({
                "input_tokens": 1200,
                "reserved_output_tokens": 4096,
                "accounting_method": "conservative"
            })
        );
        let decoded: ContextUsage = serde_json::from_value(encoded).expect("ContextUsage decodes");
        assert_eq!(decoded, usage);

        assert_eq!(
            serde_json::to_value(AccountingMethod::Exact).expect("Exact encodes"),
            json!("exact")
        );
    }

    /// Unsupported accounting errors expose a stable code and clear message.
    #[test]
    fn context_accounting_error_reports_dialect_and_code() {
        let err = ContextAccountingError::unsupported("raw_v1", "raw bodies have no typed bound");
        assert_eq!(err.code(), "SKALD_SPEC_422_CONTEXT_ACCOUNTING_UNSUPPORTED");
        assert!(err.to_string().contains("raw_v1"));
        assert!(err.to_string().contains("raw bodies"));
    }

    /// OpenAI Responses compaction items and `/v1/responses/compact` envelopes
    /// preserve opaque encrypted state verbatim across JSON round-trips.
    #[test]
    fn openai_responses_compaction_wire_round_trips() {
        let compact_req: OpenAiResponsesCompactRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "instructions": "Verify evidence strictly.",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Inspect run A"}]}
            ]
        }))
        .expect("compact request decodes");
        assert_eq!(compact_req.model, "gpt-4o");

        let compact_resp: OpenAiResponsesCompactResponse = serde_json::from_value(json!({
            "id": "cmp_123",
            "object": "response.compaction",
            "created_at": 1_740_000_010,
            "output": [
                {
                    "type": "compaction",
                    "id": "cmp_item_1",
                    "encrypted_content": "opaque-encrypted-blob-xyz"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Continue verifying run A"}]
                }
            ],
            "usage": {
                "input_tokens": 500,
                "output_tokens": 120,
                "total_tokens": 620
            }
        }))
        .expect("compact response decodes");
        assert_eq!(compact_resp.output.len(), 2);
        assert!(matches!(
            &compact_resp.output[0],
            OpenAiResponseItem::Compaction {
                id: Some(id),
                encrypted_content,
            } if id == "cmp_item_1" && encrypted_content == "opaque-encrypted-blob-xyz"
        ));

        let result = NativeCompactionResult {
            continuation: vec![MessageNum::OpenAiResponses(compact_resp.output.clone())],
            usage: compact_resp.usage.clone().map(TokenUsage::from),
        };
        let encoded = serde_json::to_value(&result).expect("NativeCompactionResult encodes");
        let decoded: NativeCompactionResult =
            serde_json::from_value(encoded).expect("NativeCompactionResult decodes");
        assert_eq!(decoded, result);
        assert_eq!(decoded.usage.as_ref().map(|u| u.input_tokens), Some(500));
        assert_eq!(decoded.usage.as_ref().map(|u| u.output_tokens), Some(120));
    }

    /// Anthropic native `compaction` content blocks preserve opaque state across round-trips.
    #[test]
    fn anthropic_compaction_block_round_trips() {
        let block: AnthropicContentBlock = serde_json::from_value(json!({
            "type": "compaction",
            "content": "Compacted summary state",
            "encrypted_content": "enc-abc"
        }))
        .expect("anthropic compaction block decodes");
        assert!(matches!(
            &block,
            AnthropicContentBlock::Compaction {
                content: Some(content),
                encrypted_content: Some(enc),
            } if content == "Compacted summary state" && enc == "enc-abc"
        ));
        let reencoded = serde_json::to_value(&block).expect("block encodes");
        assert_eq!(
            reencoded,
            json!({
                "type": "compaction",
                "content": "Compacted summary state",
                "encrypted_content": "enc-abc"
            })
        );
    }
}
