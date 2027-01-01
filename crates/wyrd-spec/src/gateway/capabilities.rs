//! Model capability discovery: what one caller may invoke and which request
//! features work together on it.
//!
//! A page describes the same decisions the gateway enforces when it routes a
//! call. It reserves neither price nor capacity, and never confirms that the
//! supplier still offers a model.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{CurrencyCode, GatewayContractError, GatewayOperation, GatewayPriceRate, ModelRef};

/// Items a capability page holds when the caller names no `limit`.
pub const GATEWAY_CAPABILITIES_PAGE: u32 = 50;

/// Most items a capability page holds.
pub const GATEWAY_CAPABILITIES_MAX_PAGE: u32 = 100;

/// `GET /v1/gateway/capabilities` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct GatewayCapabilitiesQuery {
    /// Exact `<deployment>/<model>` address to describe. An address the caller
    /// may not invoke and one that does not exist both answer an empty page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size between 1 and 100; default 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    #[cfg_attr(feature = "server", param(minimum = 1, maximum = 100))]
    pub limit: Option<u32>,
}

/// A validated [`GatewayCapabilitiesQuery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayCapabilitiesSelection {
    /// The one address to describe, or every configured one.
    pub model: Option<ModelRef>,
    /// Address the page starts after.
    pub after: Option<ModelRef>,
    /// Most items the page holds.
    limit: usize,
}

impl GatewayCapabilitiesSelection {
    /// Most items the page holds, from 1 to [`GATEWAY_CAPABILITIES_MAX_PAGE`].
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }
}

impl TryFrom<GatewayCapabilitiesQuery> for GatewayCapabilitiesSelection {
    type Error = GatewayContractError;

    /// Validates the query.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayContractError`] naming `model` or `cursor` when it is
    /// not a `<deployment>/<model>` address, or `limit` outside 1 to 100.
    fn try_from(query: GatewayCapabilitiesQuery) -> Result<Self, Self::Error> {
        let limit = query.limit.unwrap_or(GATEWAY_CAPABILITIES_PAGE);
        if !(1..=GATEWAY_CAPABILITIES_MAX_PAGE).contains(&limit) {
            return Err(GatewayContractError::new(
                "limit",
                "must be between 1 and 100",
            ));
        }
        let address =
            |value: Option<String>| value.as_deref().map(ModelRef::from_projection).transpose();
        Ok(Self {
            model: address(query.model)?,
            after: address(query.cursor).map_err(|_| {
                GatewayContractError::new("cursor", "must be a previous page's next_cursor")
            })?,
            limit: limit as usize,
        })
    }
}

/// `GET /v1/gateway/capabilities` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayCapabilitiesPage {
    /// Models the caller may invoke now, ordered by deployment then model.
    pub items: Vec<GatewayModelCapabilities>,
    /// `cursor` of the next page, absent on the last. Each page is authorized
    /// again, so a later page reflects configuration and grant changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One addressable model. A null value is unknown, never zero or unsupported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayModelCapabilities {
    /// `<deployment>/<model>` address to send as the request's `model`.
    pub address: String,
    /// Built-in supplier, such as `anthropic`, or `openai_compatible` for a
    /// workspace's own endpoint.
    pub supplier: String,
    /// Exact supplier model revision this release reviewed.
    pub revision: Option<String>,
    /// Who pays the supplier.
    pub payer: GatewayPayer,
    /// What is known about the model's price.
    pub rates: GatewayRates,
    /// Every dialect and operation the address accepts. A pair not listed is
    /// refused.
    pub operations: Vec<GatewayOperationCapabilities>,
}

/// Who pays the supplier for a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayPayer {
    /// The workspace, through its deployment's own supplier account. Wyrd
    /// charges nothing for the inference.
    Workspace,
}

/// What is known about a model's price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "basis", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayRates {
    /// Public list prices of a standard request. An estimate of what the
    /// supplier bills, not a charge.
    ReferenceEstimate {
        /// Price catalog revision, as `catalog:<revision>`.
        revision: String,
        /// When the revision was fetched.
        as_of: DateTime<Utc>,
        /// Currency of every component.
        currency: CurrencyCode,
        /// Price of each billing dimension.
        components: Vec<GatewayPriceRate>,
    },
    /// An administrator recorded the workspace's own price. Its terms are
    /// private and readable only with `gateway:read`.
    WorkspacePrivate,
    /// No price is known.
    Unknown,
}

/// What one address accepts in one dialect and operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayOperationCapabilities {
    /// Request and response format.
    pub dialect: GatewayDialect,
    /// Operation.
    pub operation: GatewayOperation,
    /// Input the model reads through this dialect.
    pub input_modalities: Option<Vec<GatewayInputModality>>,
    /// Largest input and output together, in tokens.
    pub context_tokens: Option<u64>,
    /// Largest output, in tokens.
    pub max_output_tokens: Option<u64>,
    /// Prompt cache controls a request may carry; empty when none.
    pub cache_controls: Option<Vec<GatewayCacheControl>>,
    /// Feature combinations verified end to end. A combination in neither
    /// `verified` nor `refused` is unknown, even when its parts are listed.
    pub verified: Vec<GatewayVerifiedCombination>,
    /// Smallest known feature combinations the gateway refuses before
    /// dispatch; a request adding more features to one is refused too.
    pub refused: Vec<GatewayRefusedCombination>,
}

/// Features verified to work together in one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayVerifiedCombination {
    /// The features. Alternatives one request cannot combine, such as two tool
    /// choices, were each verified with the rest.
    pub features: Vec<GatewayFeature>,
}

/// Features the gateway refuses together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayRefusedCombination {
    /// The features.
    pub features: Vec<GatewayFeature>,
    /// Request member the refusal names.
    pub field: String,
    /// Why the gateway refuses them.
    pub reason: String,
}

/// Request and response format of a public inference route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayDialect {
    /// `OpenAI`-compatible `/v1` routes.
    #[serde(rename = "openai")]
    OpenAi,
    /// Anthropic `/v1/messages`.
    AnthropicMessages,
    /// Google `/v1beta/models/{deployment}/{model}:generateContent`.
    GeminiGenerateContent,
    /// Jev `/v1/systemone`.
    JevSystemone,
    /// Gemini `/v1/decisions`.
    GeminiDecisions,
}

/// Kind of input a model reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayInputModality {
    /// Text.
    Text,
    /// Images.
    Image,
}

/// How a request controls prompt caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayCacheControl {
    /// Anthropic `cache_control` markers on content blocks.
    CacheControlMarkers,
    /// `OpenAI` `prompt_cache_key`.
    PromptCacheKey,
}

/// One request feature a combination is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GatewayFeature {
    /// Free-form text messages.
    Conversation,
    /// Typed questions answered by key.
    KeyedQuestions,
    /// An incremental answer, `stream: true`.
    Streaming,
    /// No explicit output token limit.
    UnboundedOutput,
    /// Function tools, with their calls and results replayed as history.
    FunctionTools,
    /// Function tools with `strict: true`.
    StrictTools,
    /// `tool_choice: "auto"`, or none given.
    ToolChoiceAuto,
    /// `tool_choice: "none"`.
    ToolChoiceNone,
    /// `tool_choice: "required"`.
    ToolChoiceRequired,
    /// `tool_choice` naming one function.
    ToolChoiceNamed,
    /// `parallel_tool_calls: true`, or none given.
    ParallelToolCalls,
    /// `parallel_tool_calls: false`.
    SequentialToolCalls,
    /// The supplier may keep the answer: `store: true`, or in Responses no
    /// `store: false`.
    StoredOutput,
    /// `store: false`, with the whole conversation sent in every request.
    StatelessReplay,
    /// Any JSON object: `response_format`, or Responses `text.format`, of type
    /// `json_object`.
    JsonObject,
    /// Output under a JSON Schema: `response_format`, or Responses
    /// `text.format`, of type `json_schema`. A request translated for another
    /// supplier is refused, naming the keyword, when that supplier would not
    /// enforce its schema as written. Closed objects with required scalar
    /// properties and string enums are always accepted where the feature is.
    /// Anthropic does not guarantee the capitalization of enum values on
    /// `claude-sonnet-4-6`, so compare them there without regard to case.
    JsonSchema,
    /// `reasoning_effort`, or Responses `reasoning`.
    ReasoningEffort,
    /// Image content parts.
    ImageInput,
    /// `prompt_cache_key`.
    PromptCacheKey,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Omitted bounds take the default page, and each malformed member is
    /// refused under its own name.
    ///
    /// # Panics
    /// Panics when a bound is accepted or refused otherwise.
    #[test]
    fn queries_default_and_refuse_malformed_members() {
        let selection = GatewayCapabilitiesSelection::try_from(GatewayCapabilitiesQuery::default())
            .expect("the empty query is valid");
        assert_eq!(
            (selection.model, selection.after, selection.limit),
            (None, None, 50)
        );
        let refused = |model: Option<&str>, cursor: Option<&str>, limit: Option<u32>| {
            GatewayCapabilitiesSelection::try_from(GatewayCapabilitiesQuery {
                model: model.map(str::to_owned),
                cursor: cursor.map(str::to_owned),
                limit,
            })
            .map(|selection| selection.limit)
            .map_err(|error| error.field)
        };
        assert_eq!(
            refused(Some("claude/a/b"), Some("claude/a"), Some(100)),
            Ok(100)
        );
        for (model, cursor, limit, field) in [
            (Some("claude"), None, None, "model"),
            (None, Some("claude"), None, "cursor"),
            (None, Some(""), None, "cursor"),
            (None, None, Some(0), "limit"),
            (None, None, Some(101), "limit"),
        ] {
            assert_eq!(refused(model, cursor, limit), Err(field.to_owned()));
        }
    }
}
