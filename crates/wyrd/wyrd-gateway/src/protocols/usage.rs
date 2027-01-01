//! Token usage reading shared by every protocol.
//!
//! Each protocol names where its usage object sits, how it decodes to
//! [`TokenCounts`] and which subsets it reports, through its [`Wire`]. This
//! module finds that object in an answer and normalizes the counts once.

use std::borrow::Cow;

use serde::Serialize;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;
use wyrd_spec::gateway::GatewayUsageAmount;

use super::Wire;
use crate::engine::AttemptUsage;
use crate::pricing::subset_parent;

/// Reads token usage of `wire` from a provider answer.
///
/// The usage object decodes through the matching typed Skald usage — chat,
/// Responses, then embeddings usage for `OpenAI` — and only that projection
/// is kept, as canonical JSON, so unknown or oversized members never reach
/// accounting. Normalized input and output tokens feed pricing. A missing
/// object, one no typed usage decodes, or counts whose sum overflows leave
/// usage unknown.
pub(crate) fn usage(wire: Wire, body: &Value) -> AttemptUsage {
    wire.usage_names()
        .iter()
        .find_map(|name| body.get(name))
        .map_or_else(AttemptUsage::default, |object| counted(wire, object))
}

/// Reads the usage member of a `wire` answer `body` without decoding the
/// rest.
///
/// `body` is read as `serde_json::from_str::<Value>` reads it, with the same
/// syntax, number, and nesting checks, top-level arrays and scalars included,
/// and the last of duplicate members kept, so the member is the one [`usage`]
/// finds in the whole decode. Only that member is decoded; every other value
/// is checked and dropped, so a metadata-only answer never owns its content.
///
/// # Errors
///
/// Returns the JSON error when `body` is not one JSON value or exceeds the
/// nesting limit.
pub(crate) fn usage_member(wire: Wire, body: &str) -> serde_json::Result<Option<Value>> {
    let mut deserializer = serde_json::Deserializer::from_str(body);
    let member = UsageMember(wire.usage_names()).deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(member)
}

/// Decodes the first of `names`, at most two, that a JSON object holds, and
/// checks every other value without keeping it.
///
/// Every value is read through `deserialize_any`, so `serde_json` applies the
/// same nesting limit a [`Value`] decode does. With no names it only checks
/// a value, which is how nested values are read.
struct UsageMember(&'static [&'static str]);

impl<'de> DeserializeSeed<'de> for UsageMember {
    /// The kept member, or `None` when the value holds none of the names.
    type Value = Option<Value>;

    /// Reads one value of any kind, as a [`Value`] decode does.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error for text that is not JSON or nests past
    /// its limit.
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UsageMember {
    /// The kept member, or `None` when the value holds none of the names.
    type Value = Option<Value>;

    /// Names what was expected in a decode error.
    ///
    /// # Errors
    ///
    /// Returns the formatter's write error.
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    /// A boolean holds no usage member, so this never fails.
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// A negative integer holds no usage member, so this never fails.
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// An unsigned integer holds no usage member, so this never fails.
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// A floating-point number holds no usage member, so this never fails.
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// A string holds no usage member, so this never fails.
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// A null holds no usage member, so this never fails.
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    /// Checks every element and keeps none.
    ///
    /// # Errors
    ///
    /// Returns the error of the first element that does not decode.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element_seed(Self(&[]))?.is_some() {}
        Ok(None)
    }

    /// Keeps the last value of each wanted name and checks every other value.
    ///
    /// `found` has a slot for each name [`Wire::usage_names`] may list, at most
    /// two, so indexing it by a name's position stays in bounds.
    ///
    /// # Errors
    ///
    /// Returns the error of the first member that does not decode.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found: [Option<Value>; 2] = [None, None];
        while let Some(Name(name)) = map.next_key()? {
            match self.0.iter().position(|wanted| *wanted == name) {
                Some(slot) => found[slot] = Some(map.next_value()?),
                None => {
                    map.next_value_seed(Self(&[]))?;
                }
            }
        }
        Ok(found.into_iter().flatten().next())
    }
}

/// An object member name, borrowed from the answer unless it holds escapes.
#[derive(serde::Deserialize)]
#[serde(transparent)]
struct Name<'a>(#[serde(borrow)] Cow<'a, str>);

/// Reads token usage of `wire` from its usage `object`: input and output
/// totals plus each nonzero subset of [`Wire::usage_subsets`].
///
/// Usage is unknown when the object does not decode or contradicts itself, as
/// when a subset exceeds the total it is part of, or when its input and output
/// together overflow. A translated chat completion reports no usage then
/// either, so a caller and accounting always agree on whether usage is known.
/// Pricing and token limits rely on every subset fitting its total.
pub(crate) fn counted(wire: Wire, object: &Value) -> AttemptUsage {
    let Some(TokenCounts {
        input,
        output,
        json,
    }) = wire.counts(object)
    else {
        return AttemptUsage::default();
    };
    if input.checked_add(output.unwrap_or(0)).is_none() {
        return AttemptUsage::default();
    }
    let subsets = wire.usage_subsets().iter().map(|(dimension, pointers)| {
        let quantity = pointers
            .iter()
            .find_map(|pointer| object.pointer(pointer)?.as_u64())
            .filter(|quantity| *quantity > 0);
        (*dimension, quantity)
    });
    let exceeds = |(dimension, quantity): (&str, Option<u64>)| {
        let total = match subset_parent(dimension) {
            Some("output_tokens") => output.unwrap_or(0),
            _ => input,
        };
        quantity.is_some_and(|quantity| quantity > total)
    };
    if subsets.clone().any(exceeds) {
        return AttemptUsage::default();
    }
    let normalized = [("input_tokens", Some(input)), ("output_tokens", output)]
        .into_iter()
        .chain(subsets)
        .filter_map(|(dimension, quantity)| Some((dimension, quantity?)))
        .map(|(dimension, quantity)| {
            Some(GatewayUsageAmount {
                dimension: dimension.to_owned(),
                unit: "tokens".to_owned(),
                quantity: wyrd_spec::accounting::Decimal::new(&quantity.to_string()).ok()?,
            })
        })
        .collect::<Option<Vec<_>>>();
    let Some(normalized) = normalized else {
        return AttemptUsage::default();
    };
    AttemptUsage {
        provider_usage_json: Some(json),
        normalized: Some(normalized),
    }
}

/// Token totals a protocol's typed usage decodes to.
pub(crate) struct TokenCounts {
    /// Every input token, cached ones included.
    pub(crate) input: u64,
    /// Every output token, or `None` for an operation without output tokens.
    pub(crate) output: Option<u64>,
    /// The typed projection as canonical JSON.
    pub(crate) json: String,
}

/// Usage subset dimensions, each with the JSON pointers into a usage object
/// that carry it, first match wins.
pub(crate) type UsageSubsets = &'static [(&'static str, &'static [&'static str])];

/// Decodes `object` as the typed usage `T` and serializes that projection as
/// canonical JSON, or `None` when either step fails.
pub(crate) fn typed<T: DeserializeOwned + Serialize>(object: &Value) -> Option<(T, String)> {
    let usage = T::deserialize(object).ok()?;
    let json = serde_jcs::to_string(&usage).ok()?;
    Some((usage, json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::adapter::tests::{tokens, tokens_with};

    /// Each wire's cached, cache-write, audio, and reasoning counts become
    /// subset dimensions of the input and output totals they are part of; zero
    /// or absent counts add none.
    #[test]
    fn provider_usage_details_become_subset_dimensions() {
        let cases = [
            (
                Wire::OpenAi,
                json!({"usage": {"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16,
                    "prompt_tokens_details": {"cached_tokens": 4, "audio_tokens": 0},
                    "completion_tokens_details": {"reasoning_tokens": 3, "audio_tokens": 1}}}),
                tokens_with(
                    10,
                    6,
                    &[
                        ("cache_read_input_tokens", 4),
                        ("reasoning_output_tokens", 3),
                        ("audio_output_tokens", 1),
                    ],
                ),
            ),
            (
                Wire::OpenAi,
                json!({"usage": {"input_tokens": 8, "output_tokens": 5, "total_tokens": 13,
                    "input_tokens_details": {"cached_tokens": 2},
                    "output_tokens_details": {"reasoning_tokens": 4}}}),
                tokens_with(
                    8,
                    5,
                    &[
                        ("cache_read_input_tokens", 2),
                        ("reasoning_output_tokens", 4),
                    ],
                ),
            ),
            (
                Wire::Anthropic,
                json!({"usage": {"input_tokens": 1, "output_tokens": 2,
                    "cache_read_input_tokens": 3, "cache_creation_input_tokens": 5}}),
                tokens_with(
                    9,
                    2,
                    &[
                        ("cache_read_input_tokens", 3),
                        ("cache_write_input_tokens", 5),
                    ],
                ),
            ),
            (
                Wire::Google,
                json!({"usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2,
                    "thoughtsTokenCount": 1, "cachedContentTokenCount": 6}}),
                tokens_with(
                    7,
                    3,
                    &[
                        ("cache_read_input_tokens", 6),
                        ("reasoning_output_tokens", 1),
                    ],
                ),
            ),
            (
                Wire::OpenAi,
                json!({"usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3}}),
                tokens(2, 1),
            ),
        ];
        for (wire, body, expected) in cases {
            assert_eq!(usage(wire, &body).normalized, Some(expected), "{body}");
        }
    }

    /// Provider usage decodes through the typed Skald usage of its wire: only
    /// that projection is kept, and usage that does not decode or overflows is
    /// unknown.
    #[test]
    fn provider_usage_is_typed_and_bounded() {
        let padding = "x".repeat(1 << 20);
        let chat = usage(
            Wire::OpenAi,
            &json!({"usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8, "padding": padding}}),
        );
        assert_eq!(chat.normalized, Some(tokens(3, 5)));
        let kept = chat.provider_usage_json.expect("typed usage kept");
        assert!(!kept.contains("padding") && kept.len() < 256, "{kept}");

        let responses = usage(
            Wire::OpenAi,
            &json!({"usage": {"input_tokens": 2, "output_tokens": 4, "total_tokens": 6}}),
        );
        assert_eq!(responses.normalized, Some(tokens(2, 4)));

        let anthropic = usage(
            Wire::Anthropic,
            &json!({"usage": {"input_tokens": 1, "output_tokens": 2, "cache_read_input_tokens": 3, "server_tool_use": {"web_search_requests": 9}}}),
        );
        assert_eq!(
            anthropic.normalized,
            Some(tokens_with(4, 2, &[("cache_read_input_tokens", 3)]))
        );
        assert!(
            !anthropic
                .provider_usage_json
                .expect("typed usage kept")
                .contains("server_tool_use")
        );

        for (wire, body) in [
            (
                Wire::OpenAi,
                json!({"usage": {"prompt_tokens": "3", "completion_tokens": 5, "total_tokens": 8}}),
            ),
            (
                Wire::Anthropic,
                json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}),
            ),
            (
                Wire::Google,
                json!({"usageMetadata": {"promptTokenCount": -1}}),
            ),
        ] {
            assert_eq!(usage(wire, &body), AttemptUsage::default(), "{body}");
        }
    }

    /// Counts that cannot all be true leave usage unknown, while a subset equal
    /// to its total stays known.
    #[test]
    fn contradictory_usage_is_unknown() {
        let chat = |total: u64, cached: u64, audio: u64, reasoning: u64, spoken: u64| {
            json!({"usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": total,
                "prompt_tokens_details": {"cached_tokens": cached, "audio_tokens": audio},
                "completion_tokens_details": {"reasoning_tokens": reasoning, "audio_tokens": spoken}}})
        };
        let responses = |cached: u64, reasoning: u64| {
            json!({"usage": {"input_tokens": 10, "output_tokens": 20, "total_tokens": 30,
                "input_tokens_details": {"cached_tokens": cached},
                "output_tokens_details": {"reasoning_tokens": reasoning}}})
        };
        for (wire, body, known) in [
            (Wire::OpenAi, chat(30, 10, 10, 20, 20), true),
            (Wire::OpenAi, chat(30, 11, 0, 0, 0), false),
            (Wire::OpenAi, chat(30, 0, 11, 0, 0), false),
            (Wire::OpenAi, chat(30, 0, 0, 21, 0), false),
            (Wire::OpenAi, chat(30, 0, 0, 0, 21), false),
            (Wire::OpenAi, chat(29, 0, 0, 0, 0), false),
            (Wire::OpenAi, chat(31, 0, 0, 0, 0), false),
            (Wire::OpenAiResponses, responses(10, 20), true),
            (Wire::OpenAiResponses, responses(11, 0), false),
            (Wire::OpenAiResponses, responses(0, 21), false),
        ] {
            let counted = usage(wire, &body);
            assert_eq!(counted.normalized.is_some(), known, "{body}");
            assert_eq!(counted.provider_usage_json.is_some(), known, "{body}");
        }
    }

    /// Google usage is known when its total is absent or the sum of its four
    /// parts, with tool-use prompts counted as input, and unknown otherwise.
    /// The caller of a translated chat completion reads the same counts.
    #[test]
    fn google_totals_must_account_for_every_part() {
        let base = json!({"promptTokenCount": 3, "cachedContentTokenCount": 3,
            "candidatesTokenCount": 1, "thoughtsTokenCount": 2});
        for (reported, input) in [
            (json!({}), Some(3)),
            (json!({"totalTokenCount": 6}), Some(3)),
            (json!({"toolUsePromptTokenCount": 5}), Some(8)),
            (
                json!({"toolUsePromptTokenCount": 5, "totalTokenCount": 11}),
                Some(8),
            ),
            (
                json!({"tool_use_prompt_token_count": 5, "total_token_count": 11}),
                Some(8),
            ),
            (json!({"totalTokenCount": 0}), None),
            (json!({"totalTokenCount": 5}), None),
            (json!({"totalTokenCount": 11}), None),
            (
                json!({"toolUsePromptTokenCount": 5, "totalTokenCount": 6}),
                None,
            ),
            (
                json!({"toolUsePromptTokenCount": 5, "cachedContentTokenCount": 4}),
                None,
            ),
            (json!({"toolUsePromptTokenCount": u64::MAX}), None),
        ] {
            let mut object = base.clone();
            object
                .as_object_mut()
                .expect("object")
                .extend(reported.as_object().expect("object").clone());
            let expected = input.map(|input| {
                let subsets = [
                    ("cache_read_input_tokens", 3),
                    ("reasoning_output_tokens", 2),
                ];
                tokens_with(input, 3, &subsets)
            });
            let recorded = counted(Wire::Google, &object).normalized;
            assert_eq!(recorded, expected, "{object}");
            let read = Wire::Google.chat_usage(&object).map(|usage| {
                let sum = usage.prompt_tokens + usage.completion_tokens;
                assert_eq!(usage.total_tokens, sum, "{object}");
                (usage.prompt_tokens, usage.completion_tokens)
            });
            assert_eq!(read, input.map(|input| (input, 3)), "{object}");
        }
    }
}
