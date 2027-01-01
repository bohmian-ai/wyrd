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
///
/// `None` when the object decodes as none of them, when its total is not the
/// sum of its parts, or when it reports output that is malformed, which must
/// not read as an embeddings answer without any.
pub(crate) fn counts(object: &Value) -> Option<TokenCounts> {
    let (input, output, total, json) = if let Some((usage, json)) = typed::<OpenAiUsage>(object) {
        let output = Some(usage.completion_tokens);
        (usage.prompt_tokens, output, usage.total_tokens, json)
    } else if let Some((usage, json)) = typed::<OpenAiResponsesUsage>(object) {
        let output = Some(usage.output_tokens);
        (usage.input_tokens, output, usage.total_tokens, json)
    } else if object.get("completion_tokens").is_none() {
        let (usage, json) = typed::<OpenAiEmbeddingUsage>(object)?;
        (usage.prompt_tokens, None, usage.total_tokens, json)
    } else {
        return None;
    };
    (input.checked_add(output.unwrap_or(0)) == Some(total)).then_some(TokenCounts {
        input,
        output,
        json,
    })
}
