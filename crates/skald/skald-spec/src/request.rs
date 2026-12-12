use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::wire::anthropic_messages::AnthropicMessagesRequest;
use crate::wire::anthropic_messages::AnthropicTool;
use crate::wire::google_decisions::GoogleDecisionsRequest;
use crate::wire::google_embeddings::GoogleBatchEmbedRequest;
use crate::wire::google_generate::{
    GoogleFunctionDeclaration, GoogleGenerateContentRequest, GoogleTool,
};
use crate::wire::jev::JevRequest;
use crate::wire::openai_chat::OpenAiChatRequest;
use crate::wire::openai_chat::{OpenAiFunction, OpenAiTool};
use crate::wire::openai_embeddings::OpenAiEmbeddingsRequest;
use crate::wire::openai_responses::OpenAiResponsesRequest;
use crate::wire::openai_responses::OpenAiResponsesTool;
use crate::wire::vertex_predict::VertexPredictRequest;

/// One native LLM request, tagged with the provider dialect its body speaks.
///
/// Serialized as `{"provider": "<variant>", "body": <native provider JSON>}`.
/// The tag selects the variant, so a body that does not match its named
/// dialect fails to deserialize. The tag names a wire schema, not a
/// destination: one schema served by several providers is one variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "provider", content = "body", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProviderRequest {
    /// OpenAI Chat Completions request, whether it is sent to OpenAI, a
    /// gateway, or a custom OpenAI-compatible endpoint named by
    /// [`Prompt::provider`](crate::Prompt::provider).
    OpenAiChatCompletion(OpenAiChatRequest),
    /// OpenAI Responses API request.
    OpenAiResponses(OpenAiResponsesRequest),
    /// OpenAI Embeddings request.
    OpenAiEmbeddings(OpenAiEmbeddingsRequest),
    /// Anthropic Messages request.
    AnthropicMessage(AnthropicMessagesRequest),
    /// Google GenerateContent request, sent to Gemini or, when
    /// [`Prompt::provider`](crate::Prompt::provider) is Vertex, to Vertex.
    GeminiGenerateContent(GoogleGenerateContentRequest),
    /// Google Gemini BatchEmbedContents request.
    GoogleBatchEmbed(GoogleBatchEmbedRequest),
    /// Vertex Predict request.
    VertexPredict(VertexPredictRequest),
    /// TypeSafe Jev `systemone` keyed questions about a state.
    JevSystemOne(JevRequest),
    /// Google Gemini Decisions keyed questions about one shared input.
    GeminiDecisions(GoogleDecisionsRequest),
    /// Raw provider request body that no typed variant models.
    RawV1 {
        /// Provider dispatch target for the raw body.
        provider: ProviderName,
        /// Raw provider request JSON, sent as given.
        body: Value,
    },
}

/// Which provider a request targets.
///
/// Written as one plain name: a built-in (`openai`, `anthropic`, `google`,
/// `vertex`, `jev`) or a registered custom provider name such as `local`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProviderName {
    /// OpenAI provider.
    OpenAi,
    /// Anthropic provider.
    Anthropic,
    /// Google AI Studio provider.
    Google,
    /// Google Vertex AI provider.
    Vertex,
    /// TypeSafe Jev provider.
    Jev,
    /// Registered provider not modeled by skald-spec.
    Custom(String),
}

impl ProviderName {
    /// The provider's authored name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Vertex => "vertex",
            Self::Jev => "jev",
            Self::Custom(name) => name,
        }
    }
}

impl std::str::FromStr for ProviderName {
    /// Human-readable reason a provider name was refused.
    type Err = String;

    /// Parse a built-in name, or else a custom name of lowercase ASCII
    /// letters, digits, `-`, and `_` that starts with a letter or digit.
    ///
    /// `gemini` is the gateway's built-in Gemini provider id, so it is never a
    /// custom name: a Gemini Prompt names `google`.
    ///
    /// # Errors
    ///
    /// Returns a message when a custom name is empty, uses other characters,
    /// or is `gemini`.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Ok(match name {
            "openai" => Self::OpenAi,
            "anthropic" => Self::Anthropic,
            "google" => Self::Google,
            "vertex" => Self::Vertex,
            "jev" => Self::Jev,
            "gemini" => {
                return Err(
                    "provider `gemini` is the gateway's built-in id; a Gemini Prompt names provider `google`"
                        .to_owned(),
                );
            }
            custom
                if custom.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                    && custom.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'
                    }) =>
            {
                Self::Custom(custom.to_owned())
            }
            other => {
                return Err(format!(
                    "provider `{other}` must be a built-in or a lowercase registered name"
                ));
            }
        })
    }
}

impl std::fmt::Display for ProviderName {
    /// Writes the authored spelling from [`ProviderName::as_str`].
    ///
    /// # Errors
    ///
    /// Returns the formatter's error when writing fails.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ProviderName {
    /// Serializes the authored spelling as a string.
    ///
    /// # Errors
    ///
    /// Returns the serializer's error.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProviderName {
    /// Decodes a string and parses it with [`ProviderName::from_str`](std::str::FromStr::from_str).
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error for a non-string and a custom error
    /// carrying the parse refusal for an invalid name.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for ProviderName {
    /// Names the schema `ProviderName`.
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ProviderName".into()
    }

    /// Publishes the name as a plain string schema.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

/// Provider-tool descriptor projected into native request tool fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ToolDescriptor {
    /// Provider-visible function name.
    pub name: String,
    /// Provider-visible function description.
    pub description: String,
    /// JSON Schema for function arguments.
    pub parameters: Value,
}

impl ProviderRequest {
    /// Returns the default provider for the request's dialect.
    ///
    /// OpenAI dialects default to OpenAI and `RawV1` returns its embedded
    /// provider. A Prompt can override this target with its own `provider`.
    pub fn provider(&self) -> ProviderName {
        match self {
            Self::OpenAiChatCompletion(_)
            | Self::OpenAiResponses(_)
            | Self::OpenAiEmbeddings(_) => ProviderName::OpenAi,
            Self::AnthropicMessage(_) => ProviderName::Anthropic,
            Self::GeminiGenerateContent(_)
            | Self::GoogleBatchEmbed(_)
            | Self::GeminiDecisions(_) => ProviderName::Google,
            Self::VertexPredict(_) => ProviderName::Vertex,
            Self::JevSystemOne(_) => ProviderName::Jev,
            Self::RawV1 { provider, .. } => provider.clone(),
        }
    }

    /// Whether the dialect answers with a typed object by protocol, so
    /// [`crate::adapter::ResponseAdapter::structured_output`] reads every
    /// answer without a declared JSON schema.
    ///
    /// Conversational and embedding dialects answer with text or vectors and
    /// return `false`; their structured output needs a schema-constrained
    /// Prompt.
    pub const fn answers_structured(&self) -> bool {
        match self {
            Self::JevSystemOne(_) | Self::GeminiDecisions(_) => true,
            Self::OpenAiChatCompletion(_)
            | Self::OpenAiResponses(_)
            | Self::OpenAiEmbeddings(_)
            | Self::AnthropicMessage(_)
            | Self::GeminiGenerateContent(_)
            | Self::GoogleBatchEmbed(_)
            | Self::VertexPredict(_)
            | Self::RawV1 { .. } => false,
        }
    }

    /// Return a copy of the native request with provider-specific tool fields populated.
    #[must_use]
    pub fn with_tools(mut self, tools: Vec<ToolDescriptor>) -> Self {
        if tools.is_empty() {
            return self;
        }

        match &mut self {
            Self::OpenAiChatCompletion(request) => {
                request.tools = Some(tools.iter().map(openai_chat_tool).collect());
            }
            Self::OpenAiResponses(request) => {
                request.tools = Some(tools.iter().map(openai_responses_tool).collect());
            }
            Self::AnthropicMessage(request) => {
                request.tools = Some(tools.iter().map(anthropic_tool).collect());
            }
            Self::GeminiGenerateContent(request) => {
                request.tools = Some(vec![google_tool(&tools)]);
            }
            Self::OpenAiEmbeddings(_)
            | Self::GoogleBatchEmbed(_)
            | Self::VertexPredict(_)
            | Self::JevSystemOne(_)
            | Self::GeminiDecisions(_)
            | Self::RawV1 { .. } => {}
        }

        self
    }

    /// Calculates the conservative input-token bound for this prepared request.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ContextAccountingError::Unsupported`] when this request
    /// dialect or any of its media/content parts cannot be bounded locally.
    pub fn calculate_input_tokens(
        &self,
    ) -> Result<crate::InputTokenCount, crate::ContextAccountingError> {
        crate::context::calculate_request_input_tokens(self)
    }

    /// Extracts the reserved output-token budget from this prepared request.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ContextAccountingError::Unsupported`] when this request
    /// dialect does not support conversational Agent context accounting.
    pub fn reserved_output_tokens(&self) -> Result<u64, crate::ContextAccountingError> {
        crate::context::extract_reserved_output_tokens(self)
    }

    /// Computes normalized preflight [`crate::ContextUsage`] for this prepared request.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ContextAccountingError::Unsupported`] when this request
    /// dialect or any of its media/content parts cannot be bounded locally.
    pub fn calculate_context_usage(
        &self,
    ) -> Result<crate::ContextUsage, crate::ContextAccountingError> {
        crate::context::calculate_request_context_usage(self)
    }
}

fn schema_object(value: &Value) -> Option<Map<String, Value>> {
    value.as_object().cloned()
}

fn openai_chat_tool(tool: &ToolDescriptor) -> OpenAiTool {
    OpenAiTool::Function {
        function: OpenAiFunction {
            name: tool.name.clone(),
            description: Some(tool.description.clone()),
            parameters: schema_object(&tool.parameters),
            strict: None,
        },
    }
}

fn openai_responses_tool(tool: &ToolDescriptor) -> OpenAiResponsesTool {
    OpenAiResponsesTool::Function {
        name: tool.name.clone(),
        description: Some(tool.description.clone()),
        parameters: schema_object(&tool.parameters),
        strict: None,
    }
}

fn anthropic_tool(tool: &ToolDescriptor) -> AnthropicTool {
    AnthropicTool {
        name: tool.name.clone(),
        description: Some(tool.description.clone()),
        input_schema: tool.parameters.clone(),
        cache_control: None,
        kind: None,
        display_width_px: None,
        display_height_px: None,
        display_number: None,
    }
}

/// True when a property schema is an open untyped object (`{"type": "object"}`
/// with no declared `properties` and `additionalProperties` either absent or
/// `true`). Typed map schemas (`additionalProperties: { ... }`) and closed
/// objects (`additionalProperties: false`) return `false`.
fn is_open_untyped_object(prop: &serde_json::Value) -> bool {
    let Some(obj) = prop.as_object() else {
        return false;
    };
    let is_object = obj.get("type").and_then(serde_json::Value::as_str) == Some("object");
    let has_props = obj
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|p| !p.is_empty());
    let open_additional = matches!(
        obj.get("additionalProperties"),
        None | Some(serde_json::Value::Bool(true))
    );
    is_object && !has_props && open_additional
}

/// Top-level property names of `schema` that [`google_tool`] projects from an
/// open untyped object into a JSON-encoded object string for Gemini.
///
/// The Gemini execution boundary calls this helper to decode only the exact
/// properties it projected, keeping declaration and execution in sync.
#[must_use]
pub fn gemini_projected_open_object_fields(schema: &serde_json::Value) -> Vec<String> {
    schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .map(|props| {
            props
                .iter()
                .filter(|(_, prop)| is_open_untyped_object(prop))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Projects open untyped object properties (`{"type": "object"}` with no
/// declared `properties` and `additionalProperties` absent or `true`, such as
/// `wyrd_tool.arguments`) into a JSON-string parameter on Gemini.
///
/// Gemini's `VALIDATED` function-calling grammar decoder malfunctions on open
/// empty object schemas when structured output is combined with tools; normal
/// typed object schemas and typed map schemas (`additionalProperties: { ... }`)
/// are left untouched.
fn gemini_project_parameters(mut schema: serde_json::Value) -> serde_json::Value {
    let Some(props) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return schema;
    };
    for prop in props.values_mut() {
        if is_open_untyped_object(prop) {
            let desc = prop
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map_or_else(
                    || "Compact JSON-encoded object matching the tool's input schema.".to_owned(),
                    |existing| {
                        format!(
                            "{existing} Pass as a compact JSON-encoded object string matching the tool's input schema."
                        )
                    },
                );
            *prop = serde_json::json!({
                "type": "string",
                "description": desc,
            });
        }
    }
    schema
}

fn google_tool(tools: &[ToolDescriptor]) -> GoogleTool {
    GoogleTool {
        function_declarations: Some(
            tools
                .iter()
                .map(|tool| {
                    GoogleFunctionDeclaration::json_schema(
                        tool.name.clone(),
                        Some(tool.description.clone()),
                        gemini_project_parameters(tool.parameters.clone()),
                    )
                })
                .collect(),
        ),
        google_search: None,
        google_search_retrieval: None,
        code_execution: None,
        url_context: None,
    }
}

#[cfg(test)]
mod round_trip {
    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::{json, value::RawValue};

    use crate::common;
    use crate::wire::anthropic_messages::AnthropicStopReason;
    use crate::{MessageNum, ProviderName, ProviderRequest, ProviderResponse};

    fn round_trip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let reparsed: T = serde_json::from_str(&json).unwrap();
        assert_eq!(&reparsed, value);
    }

    /// `gemini_project_parameters` projects open untyped object properties
    /// (such as `wyrd_tool.arguments`) into a JSON-string schema while leaving
    /// typed object properties and typed map schemas (`additionalProperties: { ... }`)
    /// untouched.
    #[test]
    fn gemini_project_parameters_rewrites_only_open_untyped_objects() {
        let schema = json!({
            "type": "object",
            "properties": {
                "tool": {"type": "string"},
                "arguments": {"type": "object", "additionalProperties": true, "description": "Tool args."},
                "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                "card": {"type": "object", "properties": {"name": {"type": "string"}}, "additionalProperties": false}
            },
            "required": ["tool", "arguments"],
            "additionalProperties": false
        });
        assert_eq!(
            super::gemini_projected_open_object_fields(&schema),
            vec!["arguments"]
        );
        let projected = super::gemini_project_parameters(schema);
        assert_eq!(projected["properties"]["tool"]["type"], "string");
        assert_eq!(projected["properties"]["arguments"]["type"], "string");
        assert!(
            projected["properties"]["arguments"]["description"]
                .as_str()
                .unwrap()
                .contains("JSON-encoded object string")
        );
        assert_eq!(projected["properties"]["labels"]["type"], "object");
        assert_eq!(
            projected["properties"]["labels"]["additionalProperties"]["type"],
            "string"
        );
        assert_eq!(projected["properties"]["card"]["type"], "object");
        assert_eq!(
            projected["properties"]["card"]["properties"]["name"]["type"],
            "string"
        );
    }

    #[test]
    fn provider_requests_roundtrip() {
        for request in common::provider_request_variants() {
            round_trip(&request);
        }
    }

    #[test]
    fn provider_responses_roundtrip() {
        for response in common::provider_response_variants() {
            round_trip(&response);
        }
    }

    #[test]
    fn messages_roundtrip() {
        for message in common::message_variants() {
            round_trip(&message);
        }
    }

    #[test]
    fn per_provider_wire_roundtrips() {
        round_trip(&common::openai_chat_request());
        round_trip(&common::openai_chat_response());
        round_trip(&common::openai_responses_request());
        round_trip(&common::openai_responses_response());
        round_trip(&common::anthropic_request());
        for reason in [
            AnthropicStopReason::EndTurn,
            AnthropicStopReason::MaxTokens,
            AnthropicStopReason::StopSequence,
            AnthropicStopReason::ToolUse,
            AnthropicStopReason::PauseTurn,
            AnthropicStopReason::Refusal,
        ] {
            round_trip(&common::anthropic_response(reason));
        }
        round_trip(&common::google_request());
        round_trip(&common::google_response(
            crate::wire::google_generate::GoogleFinishReason::Stop,
        ));
        round_trip(&common::vertex_predict_request());
        round_trip(&common::vertex_predict_response());
    }

    /// Every provider keeps its JSON form, and its YAML form reads back
    /// through a buffered `serde_json::Value`, the path an inline Prompt in
    /// an Agent Card takes; malformed names and the reserved `gemini` are
    /// refused.
    ///
    /// # Panics
    /// Panics when a provider name does not round-trip or a refused name is
    /// accepted.
    #[test]
    fn provider_name_yaml_reads_back_through_buffered_json() {
        assert_eq!(
            serde_json::to_value(ProviderName::Custom("mock".to_owned())).unwrap(),
            json!("mock")
        );
        for provider in [
            ProviderName::OpenAi,
            ProviderName::Anthropic,
            ProviderName::Google,
            ProviderName::Vertex,
            ProviderName::Jev,
            ProviderName::Custom("mock".to_owned()),
        ] {
            let yaml = serde_yaml::to_string(&provider).unwrap();
            let buffered: serde_json::Value = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(buffered, serde_json::to_value(&provider).unwrap());
            assert_eq!(
                serde_json::from_value::<ProviderName>(buffered).unwrap(),
                provider
            );
        }
        for refused in ["", "Local", "a b", "-x", "a/b", "gemini"] {
            assert!(
                refused.parse::<ProviderName>().is_err(),
                "{refused:?} is refused"
            );
        }
    }

    #[test]
    fn raw_v1_request_roundtrip_preserves_provider_and_body() {
        for provider in [
            ProviderName::OpenAi,
            ProviderName::Anthropic,
            ProviderName::Google,
            ProviderName::Vertex,
            ProviderName::Custom("acme".to_string()),
        ] {
            let request = common::raw_request(provider.clone());
            let json = serde_json::to_string(&request).unwrap();
            let reparsed: ProviderRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(reparsed, request);
            assert_eq!(reparsed.provider(), provider);
        }
    }

    /// Stores such as Postgres `jsonb` reorder keys, so the body may precede
    /// its tag; a raw body must still read back unchanged.
    ///
    /// # Panics
    /// Panics when the reordered request does not parse or its body changes.
    #[test]
    fn raw_v1_request_reads_back_when_body_precedes_tag() {
        let reparsed: ProviderRequest = serde_json::from_str(
            r#"{"body":{"body":{"x":1},"provider":"acme"},"provider":"raw_v1"}"#,
        )
        .unwrap();
        assert_eq!(
            reparsed,
            ProviderRequest::RawV1 {
                provider: ProviderName::Custom("acme".to_string()),
                body: json!({"x": 1}),
            }
        );
    }

    /// A body that does not match its named provider is refused, never
    /// claimed by another variant: closed wire structs reject another
    /// provider's fields, and every typed variant requires its own.
    #[test]
    fn mismatched_body_is_refused() {
        let mismatches = [
            (
                "open_ai_embeddings",
                serde_json::to_value(common::openai_chat_request()),
            ),
            (
                "vertex_predict",
                serde_json::to_value(common::google_request()),
            ),
            (
                "anthropic_message",
                serde_json::to_value(common::google_request()),
            ),
            (
                "google_batch_embed",
                serde_json::to_value(common::anthropic_request()),
            ),
            (
                "jev_system_one",
                serde_json::to_value(common::openai_chat_request()),
            ),
        ];
        for (provider, body) in mismatches {
            let request = json!({"provider": provider, "body": body.unwrap()});
            assert!(
                serde_json::from_value::<ProviderRequest>(request).is_err(),
                "{provider} refuses another provider's body"
            );
        }
    }

    #[test]
    fn raw_v1_response_and_message_roundtrip_preserve_body() {
        let response =
            ProviderResponse::RawV1(RawValue::from_string(json!({"x": 1}).to_string()).unwrap());
        round_trip(&response);

        let message =
            MessageNum::RawV1(RawValue::from_string(json!({"y": 2}).to_string()).unwrap());
        round_trip(&message);
    }
}

#[cfg(test)]
mod settings_flatten {
    use serde_json::{Value, json};

    use crate::{
        AnthropicMessagesRequest, AnthropicMessagesSettings, GoogleGenerateContentRequest,
        OpenAiChatRequest, OpenAiResponsesRequest,
    };

    #[test]
    fn openai_settings_flatten_to_top_level_json() {
        let request: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.25,
            "seed": 42,
            "logit_bias": {"123": -100}
        }))
        .unwrap();

        assert_eq!(request.settings.seed, Some(42));
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["temperature"], json!(0.25));
        assert_eq!(value["seed"], json!(42));
        assert_eq!(value["logit_bias"], json!({"123": -100}));
        assert!(value.get("settings").is_none());
    }

    #[test]
    fn openai_unmodeled_field_passthrough() {
        let request: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "future_knob": {"enabled": true}
        }))
        .unwrap();

        assert_eq!(
            request.settings.extra.get("future_knob"),
            Some(&json!({"enabled": true}))
        );
        assert_eq!(
            serde_json::to_value(request).unwrap()["future_knob"],
            json!({"enabled": true})
        );
    }

    #[test]
    fn anthropic_default_max_tokens_is_wire_default() {
        assert_eq!(AnthropicMessagesSettings::default().max_tokens, 4096);

        let request = AnthropicMessagesRequest {
            model: "claude-sonnet-4-5".to_owned(),
            messages: Vec::new(),
            system: None,
            stream: None,
            tools: None,
            tool_choice: None,
            output_config: None,
            settings: AnthropicMessagesSettings::default(),
        };
        assert_eq!(serde_json::to_value(request).unwrap()["max_tokens"], 4096);
    }

    #[test]
    fn google_generation_config_stays_nested() {
        let request: GoogleGenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generation_config": {
                "temperature": 0.125,
                "thinking_config": {"include_thoughts": true},
                "future_generation_knob": "native"
            }
        }))
        .unwrap();

        let config = request.settings.generation_config.as_ref().unwrap();
        assert_eq!(config.temperature, Some(0.125));
        assert_eq!(
            config.extra.get("future_generation_knob"),
            Some(&Value::String("native".to_owned()))
        );
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["generation_config"]["temperature"], json!(0.125));
        assert!(value.get("temperature").is_none());
    }

    #[test]
    fn google_unknown_top_level_field_is_absorbed() {
        let request: GoogleGenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "native_future": 1
        }))
        .unwrap();

        assert_eq!(request.settings.extra.get("native_future"), Some(&json!(1)));
        assert_eq!(
            serde_json::to_value(request).unwrap()["native_future"],
            json!(1)
        );
    }

    #[test]
    fn settings_requests_round_trip_each_provider() {
        let openai_chat: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.25,
            "foo": "bar"
        }))
        .unwrap();
        round_trip(openai_chat);

        let openai_responses: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
            "max_output_tokens": 64,
            "foo": "bar"
        }))
        .unwrap();
        round_trip(openai_responses);

        let anthropic: AnthropicMessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
            "max_tokens": 512,
            "foo": "bar"
        }))
        .unwrap();
        round_trip(anthropic);

        let google: GoogleGenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "cached_content": "cachedContents/abc",
            "foo": "bar"
        }))
        .unwrap();
        round_trip(google);
    }

    fn round_trip<T>(value: T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(&value).unwrap();
        let reparsed: T = serde_json::from_value(json).unwrap();
        assert_eq!(reparsed, value);
    }
}

#[cfg(test)]
mod untagged_dispatch {
    use crate::common;
    use crate::{MessageNum, ProviderResponse};

    #[test]
    fn message_num_untagged_dispatch_per_provider() {
        assert!(matches!(
            serde_json::from_value::<MessageNum>(
                serde_json::to_value(common::openai_message()).unwrap()
            )
            .unwrap(),
            MessageNum::OpenAi(_)
        ));
        assert!(matches!(
            serde_json::from_value::<MessageNum>(
                serde_json::to_value(common::anthropic_message()).unwrap()
            )
            .unwrap(),
            MessageNum::Anthropic(_)
        ));
        assert!(matches!(
            serde_json::from_value::<MessageNum>(
                serde_json::to_value(common::google_message()).unwrap()
            )
            .unwrap(),
            MessageNum::Gemini(_)
        ));
        assert!(matches!(
            serde_json::from_value::<MessageNum>(
                serde_json::to_value(common::openai_responses_response().output).unwrap()
            )
            .unwrap(),
            MessageNum::OpenAiResponses(_)
        ));
    }

    #[test]
    fn provider_response_untagged_dispatch_per_provider() {
        assert!(matches!(
            serde_json::from_value::<ProviderResponse>(
                serde_json::to_value(common::openai_chat_response()).unwrap()
            )
            .unwrap(),
            ProviderResponse::OpenAiChatCompletion(_)
        ));
        assert!(matches!(
            serde_json::from_value::<ProviderResponse>(
                serde_json::to_value(common::anthropic_response(
                    crate::wire::anthropic_messages::AnthropicStopReason::EndTurn
                ))
                .unwrap()
            )
            .unwrap(),
            ProviderResponse::AnthropicMessage(_)
        ));
        assert!(matches!(
            serde_json::from_value::<ProviderResponse>(
                serde_json::to_value(common::google_response(
                    crate::wire::google_generate::GoogleFinishReason::Stop
                ))
                .unwrap()
            )
            .unwrap(),
            ProviderResponse::GeminiGenerateContent(_)
        ));
        assert!(matches!(
            serde_json::from_value::<ProviderResponse>(
                serde_json::to_value(common::jev_response()).unwrap()
            )
            .unwrap(),
            ProviderResponse::JevSystemOne(_)
        ));
    }
}
