//! What one deployment's model accepts, described from the rules calls are
//! routed by.
//!
//! Verified combinations come from the reviewed facts [`represent`] consults,
//! and refusals from [`check`] judging one small request per feature
//! combination. Nothing here decides support, so discovery cannot disagree
//! with routing. Pure: it reads no storage, probes no supplier and resolves no
//! credential.
//!
//! [`represent`]: crate::adapter::represent

use std::sync::LazyLock;

use serde_json::{Value, json};
use wyrd_spec::gateway::{
    GatewayDialect, GatewayFeature, GatewayModelCapabilities, GatewayOperation,
    GatewayOperationCapabilities, GatewayPayer, GatewayRates, GatewayRefusedCombination,
    GatewayVerifiedCombination, ModelFacts,
};
use wyrd_spec::ids::ModelId;

use crate::adapter::check;
use crate::protocols::IngressDialect;
use crate::request::RequestJson;
use crate::snapshot::PreparedDeployment;

/// Every operation, in the order discovery lists them.
const OPERATIONS: [GatewayOperation; 8] = [
    GatewayOperation::ChatCompletions,
    GatewayOperation::Responses,
    GatewayOperation::Embeddings,
    GatewayOperation::Images,
    GatewayOperation::Audio,
    GatewayOperation::Batches,
    GatewayOperation::SystemOne,
    GatewayOperation::Decisions,
];

/// Feature combinations judged for a Chat Completions or Responses request,
/// each after the smaller ones it contains, so a refusal is reported at its
/// smallest. The first is the request without any: a model refusing that does
/// not accept the operation at all.
const COMBINATIONS: [&[GatewayFeature]; 20] = {
    use GatewayFeature as F;
    [
        &[],
        &[F::Conversation],
        &[F::Streaming],
        &[F::UnboundedOutput],
        &[F::StoredOutput],
        &[F::FunctionTools],
        &[F::StrictTools],
        &[F::JsonObject],
        &[F::JsonSchema],
        &[F::ReasoningEffort],
        &[F::ImageInput],
        &[F::PromptCacheKey],
        &[F::FunctionTools, F::ToolChoiceAuto],
        &[F::FunctionTools, F::ToolChoiceNone],
        &[F::FunctionTools, F::ToolChoiceRequired],
        &[F::FunctionTools, F::ToolChoiceNamed],
        &[F::FunctionTools, F::SequentialToolCalls],
        &[F::Streaming, F::FunctionTools],
        &[F::Streaming, F::FunctionTools, F::JsonSchema],
        &[F::Streaming, F::FunctionTools, F::ImageInput],
    ]
};

/// One Chat Completions request per entry of [`COMBINATIONS`], built once.
static CHAT_REQUESTS: LazyLock<Vec<RequestJson>> =
    LazyLock::new(|| COMBINATIONS.iter().map(|f| chat_request(f)).collect());

/// One Responses request per entry of [`COMBINATIONS`], built once.
static RESPONSES_REQUESTS: LazyLock<Vec<RequestJson>> =
    LazyLock::new(|| COMBINATIONS.iter().map(|f| responses_request(f)).collect());

/// A bounded Chat Completions request using exactly `features`.
///
/// Its message is a typed Jev request unless `features` asks for free-form
/// conversation: every other supplier reads that as ordinary text, so one
/// request judges a feature for all of them.
fn chat_request(features: &[GatewayFeature]) -> RequestJson {
    let questions = r#"{"state":"s","questions":{"q":{"type":"noul","instructions":"i"}}}"#;
    let mut body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": questions}],
        "max_completion_tokens": 16,
    });
    for feature in features {
        if let Some((member, value)) = chat_member(*feature) {
            body[member] = value;
        }
    }
    body.into()
}

/// A bounded, stateless Responses request using exactly `features`.
fn responses_request(features: &[GatewayFeature]) -> RequestJson {
    let mut body = json!({"model": "m", "input": "hi", "max_output_tokens": 16, "store": false});
    for feature in features {
        if let Some((member, value)) = responses_member(*feature) {
            body[member] = value;
        }
    }
    body.into()
}

/// The member that adds `feature` to a request of either kind, or `None` for a
/// feature the two write differently.
fn shared_member(feature: GatewayFeature) -> Option<(&'static str, Value)> {
    Some(match feature {
        GatewayFeature::Streaming => ("stream", json!(true)),
        GatewayFeature::StoredOutput => ("store", json!(true)),
        GatewayFeature::ToolChoiceAuto => ("tool_choice", json!("auto")),
        GatewayFeature::ToolChoiceNone => ("tool_choice", json!("none")),
        GatewayFeature::ToolChoiceRequired => ("tool_choice", json!("required")),
        GatewayFeature::ParallelToolCalls => ("parallel_tool_calls", json!(true)),
        GatewayFeature::SequentialToolCalls => ("parallel_tool_calls", json!(false)),
        GatewayFeature::PromptCacheKey => ("prompt_cache_key", json!("k")),
        _ => return None,
    })
}

/// The member that adds `feature` to a [`chat_request`], or `None` when the
/// request has it as it is.
fn chat_member(feature: GatewayFeature) -> Option<(&'static str, Value)> {
    let tool = |strict: bool| {
        let mut function = json!({"name": "f", "parameters": {"type": "object"}});
        if strict {
            function["strict"] = json!(true);
        }
        json!([{"type": "function", "function": function}])
    };
    Some(match feature {
        GatewayFeature::Conversation => ("messages", json!([{"role": "user", "content": "hi"}])),
        GatewayFeature::UnboundedOutput => ("max_completion_tokens", Value::Null),
        GatewayFeature::FunctionTools => ("tools", tool(false)),
        GatewayFeature::StrictTools => ("tools", tool(true)),
        GatewayFeature::ToolChoiceNamed => (
            "tool_choice",
            json!({"type": "function", "function": {"name": "f"}}),
        ),
        GatewayFeature::JsonObject => ("response_format", json!({"type": "json_object"})),
        GatewayFeature::JsonSchema => (
            "response_format",
            json!({"type": "json_schema", "json_schema": {"name": "s", "schema": {
                "type": "object", "properties": {}, "additionalProperties": false,
            }}}),
        ),
        GatewayFeature::ReasoningEffort => ("reasoning_effort", json!("low")),
        GatewayFeature::ImageInput => (
            "messages",
            json!([{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
            ]}]),
        ),
        shared => return shared_member(shared),
    })
}

/// The member that adds `feature` to a [`responses_request`], or `None` when
/// the request has it as it is.
fn responses_member(feature: GatewayFeature) -> Option<(&'static str, Value)> {
    let tool = |strict: bool| json!([{"type": "function", "name": "f", "parameters": {"type": "object"}, "strict": strict}]);
    Some(match feature {
        GatewayFeature::UnboundedOutput => ("max_output_tokens", Value::Null),
        GatewayFeature::FunctionTools => ("tools", tool(false)),
        GatewayFeature::StrictTools => ("tools", tool(true)),
        GatewayFeature::ToolChoiceNamed => {
            ("tool_choice", json!({"type": "function", "name": "f"}))
        }
        GatewayFeature::JsonObject => ("text", json!({"format": {"type": "json_object"}})),
        GatewayFeature::JsonSchema => (
            "text",
            json!({"format": {"type": "json_schema", "name": "s", "schema": {"type": "object"}}}),
        ),
        GatewayFeature::ReasoningEffort => ("reasoning", json!({"effort": "low"})),
        GatewayFeature::ImageInput => (
            "input",
            json!([{"role": "user", "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="},
            ]}]),
        ),
        shared => return shared_member(shared),
    })
}

impl PreparedDeployment {
    /// Describes `model` on this deployment, priced at `rates`.
    ///
    /// The caller has decided that `model` may be shown. A model this release
    /// reviewed no facts for is described with nulls and no verified
    /// combination, which does not say whether the supplier offers it.
    #[must_use]
    pub fn capabilities(&self, model: &ModelId, rates: GatewayRates) -> GatewayModelCapabilities {
        let facts = self.facts(model);
        GatewayModelCapabilities {
            address: format!("{}/{model}", self.name),
            supplier: self.provider_name().to_owned(),
            revision: facts.and_then(|facts| facts.revision).map(str::to_owned),
            payer: GatewayPayer::Workspace,
            rates,
            operations: OPERATIONS
                .into_iter()
                .filter(|operation| self.serves(*operation))
                .flat_map(|operation| {
                    self.provider()
                        .protocol(operation)
                        .dialects(operation)
                        .iter()
                        .filter_map(move |dialect| {
                            self.interface(model, facts, *dialect, operation)
                        })
                })
                .collect(),
        }
    }

    /// Describes one dialect and operation of `model`, or `None` when routing
    /// refuses it for this model whatever the request asks.
    fn interface(
        &self,
        model: &ModelId,
        facts: Option<&'static ModelFacts>,
        dialect: GatewayDialect,
        operation: GatewayOperation,
    ) -> Option<GatewayOperationCapabilities> {
        let refused = self.refusals(model, dialect, operation);
        if refused.iter().any(|refusal| refusal.features.is_empty()) {
            return None;
        }
        let reviewed = facts.and_then(|facts| facts.interface(dialect, operation));
        Some(GatewayOperationCapabilities {
            dialect,
            operation,
            input_modalities: reviewed.map(|reviewed| reviewed.input_modalities.to_vec()),
            context_tokens: facts.and_then(|facts| facts.context_tokens),
            max_output_tokens: facts.and_then(|facts| facts.max_output_tokens),
            cache_controls: reviewed.map(|reviewed| reviewed.cache_controls.to_vec()),
            verified: reviewed
                .map(|reviewed| reviewed.verified)
                .unwrap_or_default()
                .iter()
                .map(|combination| GatewayVerifiedCombination {
                    features: combination.features().to_vec(),
                })
                .collect(),
            refused,
        })
    }

    /// The smallest feature combinations this deployment refuses for `model`;
    /// the empty one alone when it refuses every request.
    ///
    /// A Chat Completions or Responses request is judged by [`check`], as a
    /// call is. Every other body is the supplier's own to judge, except that an
    /// operation which never streams refuses streaming.
    fn refusals(
        &self,
        model: &ModelId,
        dialect: GatewayDialect,
        operation: GatewayOperation,
    ) -> Vec<GatewayRefusedCombination> {
        let requests = match (dialect, operation) {
            (GatewayDialect::OpenAi, GatewayOperation::ChatCompletions) => &CHAT_REQUESTS,
            (GatewayDialect::OpenAi, GatewayOperation::Responses) => &RESPONSES_REQUESTS,
            _ => {
                return match crate::adapter::streams(operation) {
                    Ok(()) => Vec::new(),
                    Err(error) => vec![GatewayRefusedCombination {
                        features: vec![GatewayFeature::Streaming],
                        field: error.field,
                        reason: error.reason,
                    }],
                };
            }
        };
        let mut refused: Vec<GatewayRefusedCombination> = Vec::new();
        for (features, body) in COMBINATIONS.iter().zip(requests.iter()) {
            let known = refused
                .iter()
                .any(|smaller| smaller.features.iter().all(|f| features.contains(f)));
            if known {
                continue;
            }
            let stream = features.contains(&GatewayFeature::Streaming);
            let ingress = IngressDialect::OpenAi;
            if let Err(error) = check(ingress, operation, stream, body, self, model, None) {
                refused.push(GatewayRefusedCombination {
                    features: features.to_vec(),
                    field: error.field,
                    reason: error.reason,
                });
            }
        }
        refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::anthropic::AnthropicBetas;
    use crate::protocols::google::tests::decisions_body;

    /// Describes `model` on a deployment using `adapter`.
    ///
    /// # Panics
    /// Panics when a fixture is invalid.
    fn described(adapter: &Value, model: &str) -> (PreparedDeployment, GatewayModelCapabilities) {
        let deployment: PreparedDeployment =
            serde_json::from_value(json!({"name": "dep", "adapter": adapter, "auth": "none"}))
                .expect("deployment decodes");
        let model = ModelId::new(model).expect("model");
        let described = deployment.capabilities(&model, GatewayRates::Unknown);
        (deployment, described)
    }

    /// Every adapter a deployment may use.
    fn adapters() -> [Value; 10] {
        [
            json!("openai"),
            json!("anthropic"),
            json!("gemini"),
            json!({"vertex": {"project": "acme", "location": "us-central1"}}),
            json!("jev"),
            json!({"openai_compatible": {"base_url": "https://acme.example/v1"}}),
            json!("deepseek"),
            json!("grok"),
            json!("mistral"),
            json!("meta"),
        ]
    }

    /// The refused feature sets of the dialect at `index`.
    fn refused(item: &GatewayModelCapabilities, index: usize) -> Vec<&[GatewayFeature]> {
        item.operations[index]
            .refused
            .iter()
            .map(|refusal| refusal.features.as_slice())
            .collect()
    }

    /// The feature sets verified for the dialect at `index`.
    fn verified(item: &GatewayModelCapabilities, index: usize) -> Vec<&[GatewayFeature]> {
        item.operations[index]
            .verified
            .iter()
            .map(|combination| combination.features.as_slice())
            .collect()
    }

    /// Discovery lists a dialect for an operation of a model exactly when the
    /// gateway accepts a valid body of it there, so an Anthropic model not
    /// reviewed for Responses never lists it.
    ///
    /// # Panics
    /// Panics when a listed dialect is refused or an accepted one is missing.
    #[test]
    fn listed_dialects_are_the_accepted_ones() {
        let questions = json!({"q": {"type": "noul", "instructions": "i"}});
        let chat = [GatewayFeature::KeyedQuestions];
        let requests = [
            (
                GatewayDialect::OpenAi,
                IngressDialect::OpenAi,
                chat_request(&chat),
            ),
            (
                GatewayDialect::AnthropicMessages,
                IngressDialect::AnthropicMessages(AnthropicBetas::default()),
                json!({}).into(),
            ),
            (
                GatewayDialect::GeminiGenerateContent,
                IngressDialect::GeminiGenerateContent,
                json!({}).into(),
            ),
            (
                GatewayDialect::JevSystemone,
                IngressDialect::Jev,
                json!({"model": "m", "state": "s", "questions": questions}).into(),
            ),
            (
                GatewayDialect::GeminiDecisions,
                IngressDialect::GeminiDecisions,
                decisions_body().into(),
            ),
        ];
        let models = ["m", "claude-sonnet-4-6"];
        for (adapter, name) in adapters().iter().flat_map(|a| models.map(|m| (a, m))) {
            let model = ModelId::new(name).expect("model");
            let (deployment, item) = described(adapter, name);
            for operation in [
                GatewayOperation::ChatCompletions,
                GatewayOperation::Responses,
                GatewayOperation::SystemOne,
                GatewayOperation::Decisions,
            ] {
                for (dialect, ingress, body) in &requests {
                    let stateless = responses_request(&[]);
                    let responses = (*dialect, operation)
                        == (GatewayDialect::OpenAi, GatewayOperation::Responses);
                    let body = if responses { &stateless } else { body };
                    let accepted =
                        check(*ingress, operation, false, body, &deployment, &model, None).is_ok();
                    let listed = item
                        .operations
                        .iter()
                        .any(|entry| (entry.dialect, entry.operation) == (*dialect, operation));
                    assert_eq!(
                        listed, accepted,
                        "{adapter} {name} {operation:?} {dialect:?}"
                    );
                }
            }
        }
    }

    /// The reviewed Anthropic model publishes its streamed tool combination
    /// and nothing it cannot combine, a sibling refuses that combination, and
    /// neither says anything about what was not judged.
    ///
    /// # Panics
    /// Panics when a fact, a combination or a refusal differs.
    #[test]
    fn reviewed_and_unreviewed_models_differ_only_by_their_facts() {
        use GatewayFeature as F;
        let (_, reviewed) = described(&json!("anthropic"), "claude-sonnet-4-6");
        let (_, sibling) = described(&json!("anthropic"), "claude-sonnet-5");
        let shared: [&[F]; 7] = [
            &[F::UnboundedOutput],
            &[F::StoredOutput],
            &[F::StrictTools],
            &[F::JsonObject],
            &[F::ReasoningEffort],
            &[F::PromptCacheKey],
            &[F::Streaming, F::FunctionTools],
        ];
        assert_eq!(refused(&sibling, 0), shared);
        assert_eq!(refused(&reviewed, 0)[..6], shared[..6]);
        let combined: [&[F]; 2] = [
            &[F::Streaming, F::FunctionTools, F::JsonSchema],
            &[F::Streaming, F::FunctionTools, F::ImageInput],
        ];
        assert_eq!(refused(&reviewed, 0)[6..], combined);
        let verified = verified(&reviewed, 0);
        assert!(verified.contains(&&[F::Conversation, F::JsonSchema][..]));
        assert!(
            !verified.contains(&&[F::Conversation, F::Streaming, F::JsonSchema][..]),
            "the parts of two combinations are not a third"
        );
        assert_eq!(reviewed.operations[0].context_tokens, Some(1_000_000));
        assert_eq!(reviewed.operations[0].max_output_tokens, Some(128_000));
        for unknown in &sibling.operations {
            assert!(unknown.verified.is_empty());
            assert_eq!(
                (unknown.context_tokens, &unknown.cache_controls),
                (None, &None)
            );
        }
        assert_eq!(
            (sibling.revision, sibling.supplier.as_str()),
            (None, "anthropic")
        );
        assert!(
            refused(&reviewed, 1).is_empty(),
            "native bodies pass through"
        );
        let (_, compatible) = described(&adapters()[5], "claude-sonnet-4-6");
        assert!(compatible.operations.iter().all(|o| o.verified.is_empty()));
        assert!(refused(&compatible, 0).is_empty(), "unjudged, so unknown");
    }

    /// JSON mode, a schema and strict functions are separate verified
    /// combinations of the reviewed `OpenAI` model in both of its operations. A
    /// sibling has none, yet neither refuses anything, so native requests with
    /// unlisted combinations still pass.
    ///
    /// # Panics
    /// Panics when a combination merges with another, appears on the sibling, or
    /// a native feature is refused.
    #[test]
    fn native_output_controls_are_verified_apart_and_never_refused() {
        use GatewayFeature as F;
        let (_, reviewed) = described(&json!("openai"), "gpt-5.4");
        let (_, sibling) = described(&json!("openai"), "gpt-5.4-mini");
        for index in [0, 1] {
            let entry = &reviewed.operations[index];
            for control in [F::JsonObject, F::JsonSchema, F::StrictTools] {
                let holding: Vec<_> = entry
                    .verified
                    .iter()
                    .filter(|verified| verified.features.contains(&control))
                    .collect();
                assert_eq!(holding.len(), 1, "{control:?}");
                assert!(
                    [F::JsonObject, F::JsonSchema, F::StrictTools]
                        .iter()
                        .all(|other| *other == control || !holding[0].features.contains(other))
                );
            }
            assert!(sibling.operations[index].verified.is_empty());
            assert!(refused(&reviewed, index).is_empty());
            assert!(refused(&sibling, index).is_empty());
        }
        assert_eq!(
            [&reviewed.operations[0], &reviewed.operations[1]].map(|entry| entry.operation),
            [
                GatewayOperation::ChatCompletions,
                GatewayOperation::Responses
            ]
        );
    }

    /// The reviewed models publish the native turns their journeys prove: text
    /// whole and streamed everywhere, and a streamed tool call on Anthropic and
    /// Gemini alone. Nothing native is refused.
    ///
    /// # Panics
    /// Panics when a native interface is missing, claims more or less, or
    /// refuses a request.
    #[test]
    fn native_dialects_publish_what_their_journeys_prove() {
        use GatewayFeature as F;
        let text: [&[F]; 2] = [&[F::Conversation], &[F::Conversation, F::Streaming]];
        let call: &[F] = &[
            F::Conversation,
            F::Streaming,
            F::FunctionTools,
            F::ToolChoiceAuto,
        ];
        let [_, anthropic, gemini, vertex, ..] = adapters();
        let google = (GatewayDialect::GeminiGenerateContent, "gemini-3.5-flash");
        for (adapter, (dialect, model), expected) in [
            (
                anthropic,
                (GatewayDialect::AnthropicMessages, "claude-sonnet-4-6"),
                vec![text[0], text[1], call],
            ),
            (gemini, google, vec![text[0], text[1], call]),
            (vertex, google, text.to_vec()),
        ] {
            let (_, item) = described(&adapter, model);
            let index = item
                .operations
                .iter()
                .position(|entry| entry.dialect == dialect)
                .expect("listed");
            assert_eq!(verified(&item, index), expected, "{adapter}");
            assert!(refused(&item, index).is_empty(), "{adapter}");
        }
    }

    /// The reviewed Anthropic model publishes stateless Responses, streamed with
    /// tools the model may call, without the tool modes no journey proves, and
    /// refuses a stored answer by the member that asks for it.
    ///
    /// # Panics
    /// Panics when the entry is missing or tells anything else.
    #[test]
    fn the_reviewed_model_lists_stateless_responses() {
        use GatewayFeature as F;
        let (_, item) = described(&json!("anthropic"), "claude-sonnet-4-6");
        let entry = item
            .operations
            .iter()
            .position(|entry| entry.operation == GatewayOperation::Responses)
            .expect("listed");
        let turn: &[F] = &[
            F::Conversation,
            F::StatelessReplay,
            F::Streaming,
            F::FunctionTools,
            F::ToolChoiceAuto,
            F::ParallelToolCalls,
        ];
        assert_eq!(verified(&item, entry), [turn]);
        let expected: [&[F]; 8] = [
            &[F::UnboundedOutput],
            &[F::StoredOutput],
            &[F::StrictTools],
            &[F::JsonObject],
            &[F::JsonSchema],
            &[F::ReasoningEffort],
            &[F::ImageInput],
            &[F::PromptCacheKey],
        ];
        assert_eq!(refused(&item, entry), expected);
        assert_eq!(item.operations[entry].refused[1].field, "store");
    }

    /// Both Google channels publish the streamed tool turn for the reviewed model
    /// alone, without the parallel switch they refuse, and Gemini Decisions stays
    /// unjudged.
    ///
    /// # Panics
    /// Panics when a channel, a sibling or a native interface claims otherwise.
    #[test]
    fn google_channels_publish_the_turn_they_can_carry() {
        use GatewayFeature as F;
        let [_, _, gemini, vertex, ..] = adapters();
        for (adapter, native) in [(gemini, 2), (vertex, 1)] {
            let (_, reviewed) = described(&adapter, "gemini-3.5-flash");
            let (_, sibling) = described(&adapter, "gemini-2.5-flash");
            let [verified] = &reviewed.operations[0].verified[..] else {
                panic!("one combination expected: {reviewed:?}");
            };
            assert!(verified.features.contains(&F::ParallelToolCalls));
            assert!(!verified.features.contains(&F::SequentialToolCalls));
            let sequential = &[F::FunctionTools, F::SequentialToolCalls][..];
            assert!(refused(&reviewed, 0).contains(&sequential));
            let streamed = &[F::Streaming, F::FunctionTools][..];
            assert!(!refused(&reviewed, 0).contains(&streamed));
            assert!(refused(&sibling, 0).contains(&streamed));
            assert_eq!(reviewed.operations.len(), 1 + native);
            assert!(sibling.operations.iter().all(|o| o.verified.is_empty()));
            for entry in &reviewed.operations {
                let decisions = entry.dialect == GatewayDialect::GeminiDecisions;
                assert_eq!(entry.verified.is_empty(), decisions, "{entry:?}");
            }
        }
    }

    /// Jev answers keyed questions only: free-form chat and streaming are
    /// refused in both of its dialects' terms.
    ///
    /// # Panics
    /// Panics when Jev lists another operation or omits a refusal.
    #[test]
    fn jev_lists_only_its_keyed_operations() {
        let (_, item) = described(&json!("jev"), "jev-1.16.0");
        let listed: Vec<_> = item
            .operations
            .iter()
            .map(|entry| (entry.dialect, entry.operation))
            .collect();
        assert_eq!(
            listed,
            [
                (GatewayDialect::OpenAi, GatewayOperation::ChatCompletions),
                (GatewayDialect::JevSystemone, GatewayOperation::SystemOne),
            ]
        );
        for entry in &item.operations {
            assert_eq!(entry.verified[0].features, [GatewayFeature::KeyedQuestions]);
        }
        assert!(refused(&item, 0).contains(&&[GatewayFeature::Conversation][..]));
        for index in [0, 1] {
            assert!(refused(&item, index).contains(&&[GatewayFeature::Streaming][..]));
        }
    }

    /// `DeepSeek` lists Chat Completions and Responses alone, and publishes the
    /// streamed tool turn on both for the reviewed model only.
    ///
    /// # Panics
    /// Panics when another operation is listed or a combination differs.
    #[test]
    fn deepseek_publishes_the_turn_on_both_its_routes() {
        use GatewayOperation::{ChatCompletions, Responses};

        let [.., deepseek, _, _, _] = adapters();
        let (_, reviewed) = described(&deepseek, "deepseek-flash");
        let (_, sibling) = described(&deepseek, "deepseek-v4-pro");
        let listed = |item: &GatewayModelCapabilities| -> Vec<_> {
            item.operations
                .iter()
                .map(|entry| (entry.operation, entry.verified.len()))
                .collect()
        };
        assert_eq!(listed(&reviewed), [(ChatCompletions, 1), (Responses, 1)]);
        assert_eq!(listed(&sibling), [(ChatCompletions, 0), (Responses, 0)]);
        let features = &reviewed.operations[1].verified[0].features;
        assert!(features.contains(&GatewayFeature::FunctionTools));
        assert!(!features.contains(&GatewayFeature::ToolChoiceRequired));
        assert_eq!(reviewed.supplier, "deepseek");
    }

    /// Grok lists Responses alone, verified for the reviewed model only and only
    /// with the tool choices its journey makes, and refuses a stored answer by the member that asks for it.
    ///
    /// # Panics
    /// Panics when another operation is listed or a claim or refusal differs.
    #[test]
    fn grok_publishes_stateless_responses_alone() {
        use GatewayFeature as F;
        let [.., grok, _, _] = adapters();
        for (model, verified) in [("grok-4.7", 1), ("grok-4.7-latest", 0), ("grok-4.6", 0)] {
            let (_, item) = described(&grok, model);
            let [entry] = &item.operations[..] else {
                panic!("one operation expected: {item:?}");
            };
            assert_eq!(entry.operation, GatewayOperation::Responses);
            assert_eq!(entry.dialect, GatewayDialect::OpenAi);
            assert_eq!(entry.verified.len(), verified, "{model}");
            assert_eq!(refused(&item, 0), [&[F::StoredOutput][..]], "{model}");
            assert_eq!(entry.refused[0].field, "store");
            assert_eq!(item.supplier, "grok");
        }
        let (_, item) = described(&grok, "grok-4.7");
        let turn: &[F] = &[
            F::Conversation,
            F::StatelessReplay,
            F::Streaming,
            F::FunctionTools,
            F::ToolChoiceAuto,
            F::ToolChoiceNamed,
            F::SequentialToolCalls,
        ];
        assert_eq!(verified(&item, 0), [turn], "one call at a time");
    }

    /// Mistral and Meta list Chat Completions alone, each with what was verified
    /// of its own reviewed model: the tool turn only on Mistral, and nothing on
    /// another model or on the other supplier's.
    ///
    /// # Panics
    /// Panics when another operation is listed or a combination differs.
    #[test]
    fn mistral_and_meta_publish_chat_for_their_own_model_only() {
        let [.., mistral, meta] = adapters();
        for (adapter, model, supplier, combinations, tools) in [
            (&mistral, "mistral-large-4-0", "mistral", 3, true),
            (&meta, "muse-spark-1.3", "meta", 2, false),
            (&mistral, "mistral-large-4", "mistral", 0, false),
            (&mistral, "muse-spark-1.3", "mistral", 0, false),
            (&meta, "mistral-large-4-0", "meta", 0, false),
        ] {
            let (_, item) = described(adapter, model);
            let [chat] = &item.operations[..] else {
                panic!("one operation expected: {item:?}");
            };
            assert_eq!(chat.operation, GatewayOperation::ChatCompletions);
            assert_eq!(chat.dialect, GatewayDialect::OpenAi);
            assert_eq!(chat.verified.len(), combinations, "{supplier} {model}");
            let published = chat
                .verified
                .iter()
                .any(|verified| verified.features.contains(&GatewayFeature::FunctionTools));
            assert_eq!(published, tools, "{supplier} {model}");
            assert_eq!(item.supplier, supplier);
        }
    }

    /// No published combination contains one the gateway refuses.
    ///
    /// # Panics
    /// Panics when a verified combination contains a refused one.
    #[test]
    fn verified_combinations_are_never_refused() {
        let [
            openai,
            anthropic,
            gemini,
            vertex,
            jev,
            _,
            deepseek,
            grok,
            mistral,
            meta,
        ] = adapters();
        for (adapter, model) in [
            (openai, "gpt-5.4"),
            (anthropic, "claude-sonnet-4-6"),
            (gemini, "gemini-3.5-flash"),
            (vertex, "gemini-3.5-flash"),
            (jev, "jev-1.16.0"),
            (deepseek, "deepseek-flash"),
            (grok, "grok-4.7"),
            (mistral, "mistral-large-4-0"),
            (meta, "muse-spark-1.3"),
        ] {
            let (_, item) = described(&adapter, model);
            for entry in &item.operations {
                for verified in &entry.verified {
                    assert!(
                        entry.refused.iter().all(|refusal| {
                            !refusal
                                .features
                                .iter()
                                .all(|f| verified.features.contains(f))
                        }),
                        "{model}: {entry:?}"
                    );
                }
            }
        }
    }
}
