//! Token usage reading shared by every protocol.
//!
//! Each protocol names where its usage object sits and decodes it with its own
//! schema, through its [`Wire`]. What it decodes becomes one [`TokenCounts`],
//! which holds only counts that can all be true. Accounting and the usage a
//! translated caller reads are both built from that one value, so they cannot
//! disagree.

use std::borrow::Cow;

use serde::Serialize;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Value, json};
use skald_spec::wire::openai_chat::{
    OpenAiCompletionTokensDetails, OpenAiPromptTokensDetails, OpenAiUsage,
};
use wyrd_spec::gateway::GatewayUsageAmount;

use super::Wire;
use crate::engine::AttemptUsage;
use crate::pricing::subset_parent;

/// The token counts a provider answer `body` in `wire` format reports, or
/// `None` when it has no usage object or [`Wire::counts`] accepts none.
pub(crate) fn reported(wire: Wire, body: &Value) -> Option<TokenCounts> {
    let object = wire.usage_names().iter().find_map(|name| body.get(name))?;
    wire.counts(object)
}

/// Accounting usage of accepted `counts`; usage is unknown without any.
pub(crate) fn accounted(counts: Option<TokenCounts>) -> AttemptUsage {
    counts.map_or_else(AttemptUsage::default, |counts| counts.accounting)
}

/// Reads the usage member of a `wire` answer `body` without decoding the
/// rest.
///
/// `body` is read as `serde_json::from_str::<Value>` reads it, with the same
/// syntax, number, and nesting checks, top-level arrays and scalars included,
/// and the last of duplicate members kept, so the member is the one [`reported`]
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

/// Parts of the input and output totals a provider counts separately. `None`
/// when its protocol does not count that part.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TokenSubsets {
    /// Input tokens read from a prompt cache.
    pub(crate) cache_read: Option<u64>,
    /// Input tokens written to a prompt cache.
    pub(crate) cache_write: Option<u64>,
    /// Audio input tokens.
    pub(crate) audio_input: Option<u64>,
    /// Reasoning output tokens.
    pub(crate) reasoning: Option<u64>,
    /// Audio output tokens.
    pub(crate) audio_output: Option<u64>,
}

impl TokenSubsets {
    /// Each nonzero part under its dimension in
    /// [`wyrd_spec::gateway::GATEWAY_USAGE_SUBSETS`].
    fn amounts(self) -> impl Iterator<Item = (&'static str, u64)> {
        [
            ("cache_read_input_tokens", self.cache_read),
            ("cache_write_input_tokens", self.cache_write),
            ("audio_input_tokens", self.audio_input),
            ("reasoning_output_tokens", self.reasoning),
            ("audio_output_tokens", self.audio_output),
        ]
        .into_iter()
        .filter_map(|(dimension, quantity)| Some((dimension, quantity.filter(|part| *part > 0)?)))
    }
}

/// Token counts one usage object reported, accepted only when they can all be
/// true.
///
/// [`Self::new`] is the only constructor, so every part fits its total and no
/// sum overflows. Pricing and token limits rely on that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenCounts {
    /// Every input token, cached ones included.
    input: u64,
    /// Every output token; zero for an operation without output tokens.
    output: u64,
    /// Input and output together.
    total: u64,
    /// Parts of the input and output counted separately.
    subsets: TokenSubsets,
    /// The same counts as accounting records them.
    accounting: AttemptUsage,
}

impl TokenCounts {
    /// Accepts `input`, `output` and their `subsets`, kept for accounting with
    /// `json`, the typed usage they were decoded from as canonical JSON.
    ///
    /// `output` is `None` for an operation without output tokens. Returns
    /// `None` when input and output overflow together or differ from the
    /// `total` the provider reported, if it reported one, or when a subset
    /// exceeds the total it is part of.
    pub(crate) fn new(
        input: u64,
        output: Option<u64>,
        total: Option<u64>,
        subsets: TokenSubsets,
        json: String,
    ) -> Option<Self> {
        let produced = output.unwrap_or(0);
        let sum = input.checked_add(produced)?;
        let fits = |(dimension, quantity): (&str, u64)| {
            let parent = match subset_parent(dimension) {
                Some("output_tokens") => produced,
                _ => input,
            };
            quantity <= parent
        };
        if total.is_some_and(|total| total != sum) || !subsets.amounts().all(fits) {
            return None;
        }
        let normalized = [("input_tokens", Some(input)), ("output_tokens", output)]
            .into_iter()
            .filter_map(|(dimension, quantity)| Some((dimension, quantity?)))
            .chain(subsets.amounts())
            .map(|(dimension, quantity)| {
                Some(GatewayUsageAmount {
                    dimension: dimension.to_owned(),
                    unit: "tokens".to_owned(),
                    quantity: wyrd_spec::accounting::Decimal::new(&quantity.to_string()).ok()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            input,
            output: produced,
            total: sum,
            subsets,
            accounting: AttemptUsage {
                provider_usage_json: Some(json),
                normalized: Some(normalized),
            },
        })
    }

    /// The same counts as a translated chat completion reports them. Details
    /// appear only for the parts the provider's protocol counts.
    pub(crate) fn chat(&self) -> OpenAiUsage {
        let TokenSubsets {
            cache_read,
            audio_input,
            reasoning,
            audio_output,
            ..
        } = self.subsets;
        OpenAiUsage {
            prompt_tokens: self.input,
            completion_tokens: self.output,
            total_tokens: self.total,
            prompt_tokens_details: cache_read
                .or(audio_input)
                .map(|_| OpenAiPromptTokensDetails {
                    audio_tokens: audio_input.unwrap_or(0),
                    cached_tokens: cache_read.unwrap_or(0),
                }),
            completion_tokens_details: reasoning.or(audio_output).map(|_| {
                OpenAiCompletionTokensDetails {
                    reasoning_tokens: reasoning.unwrap_or(0),
                    audio_tokens: audio_output.unwrap_or(0),
                    ..OpenAiCompletionTokensDetails::default()
                }
            }),
        }
    }

    /// The same counts as a translated response reports them. Responses always
    /// details its totals, so a part the provider does not count is zero.
    pub(crate) fn responses(&self) -> Value {
        json!({
            "input_tokens": self.input,
            "input_tokens_details": {
                "cached_tokens": self.subsets.cache_read.unwrap_or(0),
                "cache_write_tokens": self.subsets.cache_write.unwrap_or(0),
            },
            "output_tokens": self.output,
            "output_tokens_details": {
                "reasoning_tokens": self.subsets.reasoning.unwrap_or(0),
            },
            "total_tokens": self.total,
        })
    }
}

/// Decodes `object` as the typed usage `T` and serializes that projection as
/// canonical JSON, or `None` when either step fails or `object` is not a JSON
/// object: a `T` would otherwise also decode from an array, by position.
pub(crate) fn typed<T: DeserializeOwned + Serialize>(object: &Value) -> Option<(T, String)> {
    if !object.is_object() {
        return None;
    }
    let usage = T::deserialize(object).ok()?;
    let json = serde_jcs::to_string(&usage).ok()?;
    Some((usage, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::adapter::tests::{tokens, tokens_with};

    /// Accounting usage of an answer `body`, as the adapter reads it.
    fn usage(wire: Wire, body: &Value) -> AttemptUsage {
        accounted(reported(wire, body))
    }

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
                Wire::OpenAiResponses,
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
            Wire::OpenAiResponses,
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

    /// Counts that cannot all be true, are malformed, or belong to another
    /// operation's schema leave usage unknown, while a subset equal to its total
    /// and each operation's own valid form stay known.
    #[test]
    fn contradictory_usage_is_unknown() {
        let chat = |total: u64, prompt: Value, completion: Value| {
            json!({"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": total,
                "prompt_tokens_details": prompt, "completion_tokens_details": completion})
        };
        let prompt = |details: Value| chat(30, details, Value::Null);
        let completion = |details: Value| chat(30, Value::Null, details);
        let responses = |input: Value, output: Value| {
            json!({"input_tokens": 10, "output_tokens": 20, "total_tokens": 30,
                "input_tokens_details": input, "output_tokens_details": output})
        };
        let cached = |tokens: u64| json!({"cached_tokens": tokens});
        let reasoned = |tokens: u64| json!({"reasoning_tokens": tokens});
        let embedding = json!({"prompt_tokens": 3, "total_tokens": 3});
        let full = chat(
            30,
            json!({"cached_tokens": 10, "audio_tokens": 10}),
            json!({"reasoning_tokens": 20, "audio_tokens": 20,
                "accepted_prediction_tokens": 20, "rejected_prediction_tokens": 20}),
        );
        let plain = chat(30, Value::Null, Value::Null);
        for (wire, known, unknown) in [
            (
                Wire::OpenAi,
                vec![full, plain.clone()],
                vec![
                    chat(29, Value::Null, Value::Null),
                    chat(31, Value::Null, Value::Null),
                    prompt(cached(11)),
                    prompt(json!({"audio_tokens": 11})),
                    prompt(json!({"cached_tokens": null})),
                    prompt(json!([0, 4])),
                    completion(reasoned(21)),
                    completion(json!({"audio_tokens": 21})),
                    completion(json!({"accepted_prediction_tokens": 21})),
                    completion(json!({"rejected_prediction_tokens": 21})),
                    completion(json!({"reasoning_tokens": "3"})),
                    completion(json!([0, 0, 3, 0])),
                    // Without a completion count this is an Embeddings report.
                    embedding.clone(),
                    json!({"prompt_tokens": 3, "completion_tokens": null, "total_tokens": 3}),
                    json!({"prompt_tokens": 3, "completion_tokens": "0", "total_tokens": 3}),
                    json!([3, 1, 4]),
                    responses(Value::Null, Value::Null),
                ],
            ),
            (
                Wire::OpenAiEmbeddings,
                vec![embedding],
                vec![
                    json!([3, 3]),
                    json!({"prompt_tokens": 3, "total_tokens": 4}),
                ],
            ),
            (
                Wire::OpenAiResponses,
                vec![responses(cached(10), reasoned(20))],
                vec![
                    responses(cached(11), Value::Null),
                    responses(Value::Null, reasoned(21)),
                    responses(json!([4]), Value::Null),
                    plain,
                    json!([3, 1, 4]),
                ],
            ),
        ] {
            for usage in known {
                let accounting = accounted(wire.counts(&usage));
                assert!(accounting.normalized.is_some(), "{wire:?} {usage}");
                assert!(accounting.provider_usage_json.is_some(), "{wire:?} {usage}");
            }
            for usage in unknown {
                assert_eq!(wire.counts(&usage), None, "{wire:?} {usage}");
            }
        }
    }

    /// `DeepSeek`'s top-level prompt cache counts are one more report of the same
    /// prompt: the cached count is recorded from either place, and counts that
    /// are malformed or disagree with each other or the prompt leave usage
    /// unknown. The recorded provider usage holds each cache count exactly as
    /// reported, so it never adds a zero that contradicts the accounted one.
    #[test]
    fn prompt_cache_counts_must_agree() {
        let nested = |tokens: u64| json!({"prompt_tokens_details": {"cached_tokens": tokens}});
        let hit = |value: Value| json!({"prompt_cache_hit_tokens": value});
        let miss = |value: Value| json!({"prompt_cache_miss_tokens": value});
        let all = |parts: &[Value]| {
            let mut usage =
                json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
            let object = usage.as_object_mut().expect("object");
            for part in parts {
                object.extend(part.as_object().expect("object").clone());
            }
            usage
        };
        for (parts, cached) in [
            (vec![hit(json!(4)), miss(json!(6)), nested(4)], 4),
            (vec![hit(json!(4)), miss(json!(6))], 4),
            (vec![hit(json!(10))], 10),
            (vec![hit(json!(4)), json!({"prompt_tokens_details": {}})], 4),
            (vec![nested(4), miss(json!(6))], 4),
            (vec![hit(json!(0)), miss(json!(10)), nested(0)], 0),
            // How much was cached is unreported, so none is claimed.
            (vec![miss(json!(6))], 0),
            (
                vec![miss(json!(6)), json!({"prompt_tokens_details": {}})],
                0,
            ),
        ] {
            let usage = all(&parts);
            let accounting = accounted(Wire::OpenAi.counts(&usage));
            let subsets = [("cache_read_input_tokens", cached)];
            let subsets = if cached > 0 { &subsets[..] } else { &[] };
            let expected = tokens_with(10, 2, subsets);
            assert_eq!(accounting.normalized, Some(expected), "{usage}");
            let kept = accounting.provider_usage_json.expect("usage kept");
            let kept: Value = serde_json::from_str(&kept).expect("JSON");
            for count in [
                "/prompt_cache_hit_tokens",
                "/prompt_cache_miss_tokens",
                "/prompt_tokens_details/cached_tokens",
            ] {
                assert_eq!(
                    kept.pointer(count),
                    usage.pointer(count),
                    "{count}: {usage}"
                );
            }
        }
        let mut refused = vec![
            vec![hit(json!(4)), miss(json!(5))],
            vec![hit(json!(4)), miss(json!(7))],
            vec![hit(json!(u64::MAX)), miss(json!(11))],
            vec![hit(json!(11))],
            vec![miss(json!(11))],
            vec![hit(json!(4)), nested(3)],
            vec![hit(json!(4)), nested(0)],
            vec![nested(4), miss(json!(5))],
        ];
        for bad in [Value::Null, json!(-1), json!(4.5), json!("4"), json!([4])] {
            refused.push(vec![hit(bad.clone())]);
            refused.push(vec![miss(bad)]);
        }
        for parts in refused {
            let usage = all(&parts);
            assert_eq!(Wire::OpenAi.counts(&usage), None, "{usage}");
        }
    }

    /// Details of another operation's schema are unknown members: they neither
    /// supply nor override a count.
    #[test]
    fn foreign_details_never_supply_a_count() {
        let chat = json!({"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30,
            "input_tokens_details": {"cached_tokens": 4},
            "output_tokens_details": {"reasoning_tokens": 25}});
        let responses = json!({"input_tokens": 10, "output_tokens": 20, "total_tokens": 30,
            "input_tokens_details": {"cached_tokens": 0},
            "prompt_tokens_details": {"cached_tokens": 4, "audio_tokens": 4},
            "completion_tokens_details": {"reasoning_tokens": 25}});
        for (wire, usage) in [(Wire::OpenAi, chat), (Wire::OpenAiResponses, responses)] {
            let accounting = accounted(wire.counts(&usage));
            assert_eq!(accounting.normalized, Some(tokens(10, 20)), "{usage}");
        }
    }

    /// Google usage is known when it counts something and its total is absent or
    /// the sum of its four parts, with tool-use prompts counted as input. A
    /// malformed, empty, positional or contradictory report is unknown. The
    /// caller of a translated chat completion reads the same counts.
    #[test]
    fn google_totals_must_account_for_every_part() {
        let parts = |reported: Value| {
            let mut object = json!({"promptTokenCount": 3, "cachedContentTokenCount": 3,
                "candidatesTokenCount": 1, "thoughtsTokenCount": 2});
            object
                .as_object_mut()
                .expect("object")
                .extend(reported.as_object().expect("object").clone());
            object
        };
        let mut cases = vec![
            (parts(json!({})), Some((3, 3))),
            (parts(json!({"totalTokenCount": 6})), Some((3, 3))),
            (parts(json!({"toolUsePromptTokenCount": 5})), Some((8, 3))),
            (
                parts(json!({"toolUsePromptTokenCount": 5, "totalTokenCount": 11})),
                Some((8, 3)),
            ),
            (
                parts(json!({"tool_use_prompt_token_count": 5, "total_token_count": 11})),
                Some((8, 3)),
            ),
            (parts(json!({"trafficType": "ON_DEMAND"})), Some((3, 3))),
            (parts(json!({"totalTokenCount": 0})), None),
            (parts(json!({"totalTokenCount": 5})), None),
            (parts(json!({"totalTokenCount": 11})), None),
            (
                parts(json!({"toolUsePromptTokenCount": 5, "totalTokenCount": 6})),
                None,
            ),
            (
                parts(json!({"toolUsePromptTokenCount": 5, "cachedContentTokenCount": 4})),
                None,
            ),
            (parts(json!({"toolUsePromptTokenCount": u64::MAX})), None),
            // A part Google leaves out is zero beside one it counted.
            (json!({"promptTokenCount": 8}), Some((8, 0))),
            (
                json!({"thoughtsTokenCount": 2, "totalTokenCount": 2}),
                Some((0, 2)),
            ),
            (
                json!({"promptTokenCount": 0, "totalTokenCount": 0}),
                Some((0, 0)),
            ),
            (json!({"totalTokenCount": 0}), Some((0, 0))),
            (json!({"totalTokenCount": 4}), None),
            (json!({"cachedContentTokenCount": 0}), None),
            (json!({"trafficType": "ON_DEMAND"}), None),
            (json!({}), None),
            (json!([]), None),
            (json!([3, 1]), None),
            (Value::Null, None),
        ];
        for member in [
            "promptTokenCount",
            "candidatesTokenCount",
            "toolUsePromptTokenCount",
            "thoughtsTokenCount",
            "cachedContentTokenCount",
            "totalTokenCount",
        ] {
            cases.push((parts(json!({member: null})), None));
        }
        for (object, expected) in cases {
            let body = json!({"usageMetadata": object});
            let counts = reported(Wire::Google, &body);
            let read = counts.as_ref().map(|counts| {
                let usage = counts.chat();
                let sum = usage.prompt_tokens + usage.completion_tokens;
                assert_eq!(usage.total_tokens, sum, "{object}");
                (usage.prompt_tokens, usage.completion_tokens)
            });
            assert_eq!(read, expected, "{object}");
            let recorded = accounted(counts).normalized.map(|amounts| {
                let of = |dimension: &str| {
                    amounts
                        .iter()
                        .find(|amount| amount.dimension == dimension)
                        .and_then(|amount| amount.quantity.as_str().parse::<u64>().ok())
                };
                (
                    of("input_tokens").expect("input"),
                    of("output_tokens").expect("output"),
                )
            });
            assert_eq!(recorded, expected, "{object}");
        }
    }
}
