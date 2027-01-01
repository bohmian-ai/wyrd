//! `OpenAI` token usage. Each operation is read with its own schema only, so a
//! malformed report is never taken for another operation's.

use serde_json::Value;
use skald_spec::wire::openai_chat::OpenAiUsage;
use skald_spec::wire::openai_embeddings::OpenAiEmbeddingUsage;
use skald_spec::wire::openai_responses::OpenAiResponsesUsage;

use crate::protocols::usage::{TokenCounts, TokenSubsets, typed};

/// Members of a Chat Completions usage object that carry its counts.
pub(crate) const CHAT_USAGE_MEMBERS: &[&str] = &[
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "prompt_tokens_details",
    "completion_tokens_details",
];

/// Members of a Responses usage object that carry its counts.
pub(crate) const RESPONSES_USAGE_MEMBERS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "input_tokens_details",
    "output_tokens_details",
];

/// Token counts of a Chat Completions usage `object`, or `None` when it does
/// not decode or contradicts itself, which more accepted or rejected prediction
/// tokens than completion tokens also do.
pub(crate) fn chat_counts(object: &Value) -> Option<TokenCounts> {
    if !detailed(object, "prompt_tokens_details") || !detailed(object, "completion_tokens_details")
    {
        return None;
    }
    let (usage, json) = typed::<OpenAiUsage>(object)?;
    let prompt = usage.prompt_tokens_details.unwrap_or_default();
    let completion = usage.completion_tokens_details.unwrap_or_default();
    let predicted = completion
        .accepted_prediction_tokens
        .max(completion.rejected_prediction_tokens);
    if predicted > usage.completion_tokens {
        return None;
    }
    TokenCounts::new(
        usage.prompt_tokens,
        Some(usage.completion_tokens),
        Some(usage.total_tokens),
        TokenSubsets {
            cache_read: Some(prompt.cached_tokens),
            audio_input: Some(prompt.audio_tokens),
            reasoning: Some(completion.reasoning_tokens),
            audio_output: Some(completion.audio_tokens),
            ..TokenSubsets::default()
        },
        json,
    )
}

/// Token counts of a Responses usage `object`, whose form Images and Audio
/// answers share, or `None` when it does not decode or contradicts itself.
pub(crate) fn responses_counts(object: &Value) -> Option<TokenCounts> {
    if !detailed(object, "input_tokens_details") || !detailed(object, "output_tokens_details") {
        return None;
    }
    let (usage, json) = typed::<OpenAiResponsesUsage>(object)?;
    TokenCounts::new(
        usage.input_tokens,
        Some(usage.output_tokens),
        Some(usage.total_tokens),
        TokenSubsets {
            cache_read: usage.input_tokens_details.map(|input| input.cached_tokens),
            reasoning: usage
                .output_tokens_details
                .map(|output| output.reasoning_tokens),
            ..TokenSubsets::default()
        },
        json,
    )
}

/// Token counts of an Embeddings usage `object`, which has no output tokens, or
/// `None` when it does not decode or its total is not its input.
pub(crate) fn embedding_counts(object: &Value) -> Option<TokenCounts> {
    let (usage, json) = typed::<OpenAiEmbeddingUsage>(object)?;
    TokenCounts::new(
        usage.prompt_tokens,
        None,
        Some(usage.total_tokens),
        TokenSubsets::default(),
        json,
    )
}

/// Whether the details `member` of a usage `object` is absent, null or an
/// object. An array would otherwise decode by position.
fn detailed(object: &Value, member: &str) -> bool {
    object
        .get(member)
        .is_none_or(|details| details.is_null() || details.is_object())
}
