//! `OpenAI` token usage. Each operation is read with its own schema only, so a
//! malformed report is never taken for another operation's.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use skald_spec::wire::openai_chat::OpenAiCompletionTokensDetails;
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
    "prompt_cache_hit_tokens",
    "prompt_cache_miss_tokens",
];

/// Members of a Responses usage object that carry its counts.
pub(crate) const RESPONSES_USAGE_MEMBERS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "input_tokens_details",
    "output_tokens_details",
];

/// A Chat Completions usage object, with the prompt cache counts `DeepSeek`
/// adds at its top level.
///
/// It is recorded as the provider usage, so a cache count the provider left
/// out stays absent. Skald's `OpenAiUsage` reads one as zero, which could
/// contradict a count reported elsewhere in the object.
#[derive(Deserialize, Serialize)]
struct ChatUsage {
    /// Every prompt token, cached ones included.
    prompt_tokens: u64,
    /// Every completion token.
    completion_tokens: u64,
    /// Prompt and completion together.
    total_tokens: u64,
    /// Parts of the prompt counted separately.
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    /// Parts of the completion counted separately.
    #[serde(default)]
    completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
    /// Prompt tokens read from the prompt cache.
    #[serde(
        default,
        deserialize_with = "reported",
        skip_serializing_if = "Option::is_none"
    )]
    prompt_cache_hit_tokens: Option<u64>,
    /// Prompt tokens the prompt cache did not hold.
    #[serde(
        default,
        deserialize_with = "reported",
        skip_serializing_if = "Option::is_none"
    )]
    prompt_cache_miss_tokens: Option<u64>,
}

/// Parts of a Chat Completions prompt counted separately.
#[derive(Default, Deserialize, Serialize)]
struct PromptDetails {
    /// Audio prompt tokens, zero when absent.
    #[serde(default)]
    audio_tokens: u64,
    /// Prompt tokens read from the prompt cache, absent when not reported.
    #[serde(
        default,
        deserialize_with = "reported",
        skip_serializing_if = "Option::is_none"
    )]
    cached_tokens: Option<u64>,
}

impl ChatUsage {
    /// Prompt tokens read from the cache, from the details or the top level,
    /// if either reported them. An uncached count alone never implies one.
    fn cached(&self) -> Option<u64> {
        self.prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .or(self.prompt_cache_hit_tokens)
    }

    /// Whether the prompt cache counts can all be true.
    ///
    /// Two cached counts must be equal, either part must fit the prompt, and
    /// the cached and uncached parts must add up to it.
    fn consistent(&self) -> bool {
        let (hit, miss) = (self.prompt_cache_hit_tokens, self.prompt_cache_miss_tokens);
        let (cached, prompt) = (self.cached(), self.prompt_tokens);
        let agreed = hit.is_none() || hit == cached;
        agreed
            && match (cached, miss) {
                (Some(cached), Some(miss)) => cached.checked_add(miss) == Some(prompt),
                (Some(part), None) | (None, Some(part)) => part <= prompt,
                (None, None) => true,
            }
    }
}

/// Decodes a count that is present, so an explicit null is malformed rather
/// than absent.
///
/// # Errors
/// Returns the deserializer's error for anything but an unsigned integer.
fn reported<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
}

/// Token counts of a Chat Completions usage `object`, or `None` when it does
/// not decode or contradicts itself, which more accepted or rejected prediction
/// tokens than completion tokens, or prompt cache counts that disagree, also
/// do.
pub(crate) fn chat_counts(object: &Value) -> Option<TokenCounts> {
    if !detailed(object, "prompt_tokens_details") || !detailed(object, "completion_tokens_details")
    {
        return None;
    }
    let (usage, json) = typed::<ChatUsage>(object)?;
    if !usage.consistent() {
        return None;
    }
    let cached = usage.cached();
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
            cache_read: cached,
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
