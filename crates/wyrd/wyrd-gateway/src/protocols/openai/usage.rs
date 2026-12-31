//! `OpenAI` token usage: one reading for Chat, Responses and Embeddings.

use serde_json::Value;
use skald_spec::wire::openai_chat::OpenAiUsage;
use skald_spec::wire::openai_embeddings::OpenAiEmbeddingUsage;
use skald_spec::wire::openai_responses::OpenAiResponsesUsage;

use crate::protocols::usage::{TokenCounts, UsageSubsets, typed};

/// Usage subset dimensions `OpenAI` reports.
pub(crate) const USAGE_SUBSETS: UsageSubsets = &[
    (
        "cache_read_input_tokens",
        &[
            "/prompt_tokens_details/cached_tokens",
            "/input_tokens_details/cached_tokens",
        ],
    ),
    (
        "audio_input_tokens",
        &["/prompt_tokens_details/audio_tokens"],
    ),
    (
        "reasoning_output_tokens",
        &[
            "/completion_tokens_details/reasoning_tokens",
            "/output_tokens_details/reasoning_tokens",
        ],
    ),
    (
        "audio_output_tokens",
        &["/completion_tokens_details/audio_tokens"],
    ),
];

/// Token totals of a chat, Responses, or embeddings usage `object`, tried in
/// that order.
pub(crate) fn counts(object: &Value) -> Option<TokenCounts> {
    typed::<OpenAiUsage>(object)
        .map(|(usage, json)| (usage.prompt_tokens, Some(usage.completion_tokens), json))
        .or_else(|| {
            typed::<OpenAiResponsesUsage>(object)
                .map(|(usage, json)| (usage.input_tokens, Some(usage.output_tokens), json))
        })
        .or_else(|| {
            typed::<OpenAiEmbeddingUsage>(object)
                .map(|(usage, json)| (usage.prompt_tokens, None, json))
        })
        .map(|(input, output, json)| TokenCounts {
            input,
            output,
            json,
        })
}
