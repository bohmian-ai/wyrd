//! Provider deployment, adapter, and upstream authentication contracts.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

use super::{
    BUILTIN_PROVIDER_IDS, GatewayCacheControl, GatewayContractError, GatewayDialect,
    GatewayFeature, GatewayInputModality, GatewayOperation, INACTIVE_PROVIDER_IDS,
    ProviderCredentialView, ProviderCredentialWrite,
};
use crate::auth::AbsoluteUrl;
use crate::ids::{ModelId, ProviderCredentialName, ProviderDeploymentName, ProviderId};

/// Header names an upstream API-key header may never use.
///
/// These carry caller identity, routing, framing, or connection semantics the
/// gateway owns; allowing a tenant to set them would forward or forge them.
const RESERVED_HEADERS: [&str; 20] = [
    "authorization",
    "proxy-authorization",
    "proxy-authenticate",
    "www-authenticate",
    "host",
    "forwarded",
    "via",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "content-length",
    "content-type",
    "cookie",
    "set-cookie",
    "x-real-ip",
    "wyrd-request-id",
];

/// Header-name prefixes an upstream API-key header may never use.
const RESERVED_HEADER_PREFIXES: [&str; 4] = ["proxy-", "x-forwarded-", "sec-", "wyrd-"];

/// Upstream protocol family a deployment speaks.
///
/// The built-in variants use Skald's typed provider protocols and authenticate
/// with a credential of their reserved provider identity. `OpenAiCompatible`
/// uses the standard OpenAI routes under `base_url` with a credential of any
/// non-reserved provider identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub enum ProviderAdapter {
    /// OpenAI native protocol.
    #[serde(rename = "openai")]
    OpenAi,
    /// Anthropic Messages protocol.
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Google Gemini GenerateContent protocol.
    #[serde(rename = "gemini")]
    Gemini,
    /// Google Vertex GenerateContent protocol.
    #[serde(rename = "vertex")]
    Vertex {
        /// Google Cloud project identifier.
        project: VertexLocation,
        /// Google Cloud location, such as `us-central1`.
        location: VertexLocation,
    },
    /// TypeSafe Jev `systemone` question protocol.
    #[serde(rename = "jev")]
    Jev,
    /// `DeepSeek` Chat Completions and stateless Responses, at its own fixed
    /// endpoint.
    #[serde(rename = "deepseek")]
    DeepSeek,
    /// xAI Grok. Read from storage only: this release serves no operation on
    /// it and refuses to write it.
    #[serde(rename = "grok")]
    Grok,
    /// Mistral Chat Completions, at its own fixed endpoint.
    #[serde(rename = "mistral")]
    Mistral,
    /// Meta Chat Completions without stop sequences, at its own fixed endpoint.
    /// Meta's terms require its written authorization for use through a
    /// gateway, also with a tenant's own key; Wyrd does not check for one.
    #[serde(rename = "meta")]
    Meta,
    /// Standard OpenAI-compatible routes under a tenant base URL.
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible {
        /// Absolute base URL whose standard OpenAI routes the deployment uses.
        base_url: AbsoluteUrl,
    },
}

impl ProviderAdapter {
    /// Reserved credential-provider identity a built-in adapter requires, or
    /// `None` for `OpenAiCompatible`.
    #[must_use]
    pub const fn builtin_provider(&self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("openai"),
            Self::Anthropic => Some("anthropic"),
            Self::Gemini => Some("gemini"),
            Self::Vertex { .. } => Some("vertex"),
            Self::Jev => Some("jev"),
            Self::DeepSeek => Some("builtin:deepseek"),
            Self::Grok => Some("builtin:grok"),
            Self::Mistral => Some("builtin:mistral"),
            Self::Meta => Some("builtin:meta"),
            Self::OpenAiCompatible { .. } => None,
        }
    }

    /// Whether a credential of `provider` may authenticate this adapter.
    ///
    /// A built-in adapter accepts only its reserved provider identity, and
    /// `OpenAiCompatible` only a non-reserved one. The deployment name never
    /// takes part, so naming a deployment cannot widen credential matching.
    #[must_use]
    pub fn accepts_credential_provider(&self, provider: &ProviderId) -> bool {
        match self.builtin_provider() {
            Some(reserved) => reserved == provider.as_str(),
            None => !BUILTIN_PROVIDER_IDS.contains(&provider.as_str()),
        }
    }

    /// Whether the gateway carries `operation` over this adapter.
    ///
    /// This is the typed capability source: deployment validation, request
    /// preparation, and the published operation-support table all agree with
    /// it. `OpenAI`-protocol adapters carry every `OpenAI` operation natively;
    /// Vertex adapters carry Chat Completions only. Anthropic also carries
    /// Responses, for models [verified](VerifiedCombination::StatelessResponses)
    /// on it, and Gemini [`GatewayOperation::Decisions`]. Jev alone carries
    /// [`GatewayOperation::SystemOne`], plus Chat Completions as a
    /// pass-through whose last user message is the typed Jev request; it
    /// never streams, embeds, or calls tools. `DeepSeek` carries Chat
    /// Completions and Responses, Mistral and Meta Chat Completions only. Grok
    /// is only read from storage, so it carries nothing.
    #[must_use]
    pub const fn serves(&self, operation: GatewayOperation) -> bool {
        match self {
            Self::OpenAi | Self::OpenAiCompatible { .. } => !matches!(
                operation,
                GatewayOperation::SystemOne | GatewayOperation::Decisions
            ),
            Self::Gemini => matches!(
                operation,
                GatewayOperation::ChatCompletions | GatewayOperation::Decisions
            ),
            Self::Anthropic => matches!(
                operation,
                GatewayOperation::ChatCompletions | GatewayOperation::Responses
            ),
            Self::Vertex { .. } | Self::Mistral | Self::Meta => {
                matches!(operation, GatewayOperation::ChatCompletions)
            }
            Self::Jev => matches!(
                operation,
                GatewayOperation::SystemOne | GatewayOperation::ChatCompletions
            ),
            Self::DeepSeek => matches!(
                operation,
                GatewayOperation::ChatCompletions | GatewayOperation::Responses
            ),
            Self::Grok => false,
        }
    }

    /// Whether this release may store a deployment of this adapter.
    ///
    /// False for a built-in it only reads, which serves nothing and must not
    /// be offered to callers.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.builtin_provider()
            .is_none_or(|provider| !INACTIVE_PROVIDER_IDS.contains(&provider))
    }
}

/// A set of request features a deployment carries together.
///
/// Each value is one combination reviewed end to end, through a translation or
/// in the provider's own dialect. Support for its parts,
/// for another model of the family, or for a similar combination never implies
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerifiedCombination {
    /// A streamed `OpenAI` Chat Completions answer to a text conversation
    /// with non-strict function tools: any mode or named tool choice, one or
    /// several calls, the parallel-call switch, and the replay of those calls
    /// with their results.
    StreamedChatTools,
    /// An `OpenAI` Responses answer, whole or streamed, to a text conversation
    /// the caller replays in full with `store: false` and an output limit: with
    /// or without non-strict function tools, any mode or named tool choice, one
    /// or several calls, and the parallel-call switch.
    StatelessResponses,
    /// [`Self::StreamedChatTools`] without the parallel-call switch, for a
    /// supplier that cannot be told to call one function at a time. The replay
    /// includes the opaque signature the supplier attached to a call.
    StreamedParallelChatTools,
    /// A streamed tool turn in the supplier's own format: the model chooses
    /// whether to call one or several functions, and those calls are replayed
    /// with their results. It enables no translation. A forced or forbidden
    /// call is not part of it, because `DeepSeek`'s default reasoning mode
    /// refuses the former.
    StreamedNativeTools,
    /// Jev's typed questions about one text, answered whole by key, either
    /// natively or as the last user message of a Chat Completions request.
    KeyedQuestions,
    /// A bounded text conversation answered whole.
    Text,
    /// A bounded text conversation answered as a stream.
    StreamedText,
    /// A text conversation answered with one JSON object of any shape.
    JsonObject,
    /// A text conversation answered under a JSON Schema of closed objects with
    /// required scalar properties and string enums. The enum values'
    /// capitalization is the supplier's to keep.
    JsonSchema,
    /// Strict function tools the model may call, one at a time.
    StrictTools,
    /// A text conversation holding an image.
    ImageInput,
    /// A text conversation with an explicit reasoning effort.
    ReasoningEffort,
}

impl VerifiedCombination {
    /// The request features discovery names the combination by.
    #[must_use]
    pub const fn features(self) -> &'static [GatewayFeature] {
        match self {
            Self::StreamedChatTools => &[
                GatewayFeature::Conversation,
                GatewayFeature::Streaming,
                GatewayFeature::FunctionTools,
                GatewayFeature::ToolChoiceAuto,
                GatewayFeature::ToolChoiceNone,
                GatewayFeature::ToolChoiceRequired,
                GatewayFeature::ToolChoiceNamed,
                GatewayFeature::ParallelToolCalls,
                GatewayFeature::SequentialToolCalls,
            ],
            Self::StatelessResponses => &[
                GatewayFeature::Conversation,
                GatewayFeature::StatelessReplay,
                GatewayFeature::Streaming,
                GatewayFeature::FunctionTools,
                GatewayFeature::ToolChoiceAuto,
                GatewayFeature::ToolChoiceNone,
                GatewayFeature::ToolChoiceRequired,
                GatewayFeature::ToolChoiceNamed,
                GatewayFeature::ParallelToolCalls,
                GatewayFeature::SequentialToolCalls,
            ],
            Self::StreamedParallelChatTools => &[
                GatewayFeature::Conversation,
                GatewayFeature::Streaming,
                GatewayFeature::FunctionTools,
                GatewayFeature::ToolChoiceAuto,
                GatewayFeature::ToolChoiceNone,
                GatewayFeature::ToolChoiceRequired,
                GatewayFeature::ToolChoiceNamed,
                GatewayFeature::ParallelToolCalls,
            ],
            Self::StreamedNativeTools => &[
                GatewayFeature::Conversation,
                GatewayFeature::Streaming,
                GatewayFeature::FunctionTools,
                GatewayFeature::ToolChoiceAuto,
                GatewayFeature::ParallelToolCalls,
            ],
            Self::KeyedQuestions => &[GatewayFeature::KeyedQuestions],
            Self::Text => &[GatewayFeature::Conversation],
            Self::StreamedText => &[GatewayFeature::Conversation, GatewayFeature::Streaming],
            Self::JsonObject => &[GatewayFeature::Conversation, GatewayFeature::JsonObject],
            Self::JsonSchema => &[GatewayFeature::Conversation, GatewayFeature::JsonSchema],
            Self::StrictTools => &[
                GatewayFeature::Conversation,
                GatewayFeature::StrictTools,
                GatewayFeature::ToolChoiceAuto,
                GatewayFeature::SequentialToolCalls,
            ],
            Self::ImageInput => &[GatewayFeature::Conversation, GatewayFeature::ImageInput],
            Self::ReasoningEffort => &[
                GatewayFeature::Conversation,
                GatewayFeature::ReasoningEffort,
            ],
        }
    }
}

/// Reviewed facts of one exact supplier model, shipped with this release.
#[derive(Debug, PartialEq, Eq)]
pub struct ModelFacts {
    /// Built-in provider identity the facts were reviewed on.
    provider: &'static str,
    /// Exact native model identifier.
    model: &'static str,
    /// Supplier revision the identifier is pinned to, where known.
    pub revision: Option<&'static str>,
    /// Largest input and output together, in tokens.
    pub context_tokens: Option<u64>,
    /// Largest output, in tokens.
    pub max_output_tokens: Option<u64>,
    /// What was reviewed per dialect and operation.
    interfaces: &'static [InterfaceFacts],
}

/// Reviewed facts of one model in one dialect and operation.
#[derive(Debug, PartialEq, Eq)]
pub struct InterfaceFacts {
    /// Request and response format.
    dialect: GatewayDialect,
    /// Operation.
    operation: GatewayOperation,
    /// Input the model reads through the dialect.
    pub input_modalities: &'static [GatewayInputModality],
    /// Prompt cache controls a request may carry.
    pub cache_controls: &'static [GatewayCacheControl],
    /// Combinations verified end to end.
    pub verified: &'static [VerifiedCombination],
}

impl ModelFacts {
    /// The facts of `operation` in `dialect`, if they were reviewed.
    #[must_use]
    pub fn interface(
        &self,
        dialect: GatewayDialect,
        operation: GatewayOperation,
    ) -> Option<&'static InterfaceFacts> {
        self.interfaces
            .iter()
            .find(|facts| facts.dialect == dialect && facts.operation == operation)
    }
}

/// What was verified of `gpt-5.4`, alike in Chat Completions and Responses.
const GPT_5_4: &[VerifiedCombination] = &[
    VerifiedCombination::Text,
    VerifiedCombination::StreamedText,
    VerifiedCombination::JsonObject,
    VerifiedCombination::JsonSchema,
    VerifiedCombination::StrictTools,
    VerifiedCombination::ImageInput,
    VerifiedCombination::ReasoningEffort,
];

/// What was reviewed of a Gemini model, on each Google channel separately.
const GOOGLE_INTERFACES: &[InterfaceFacts] = &[
    InterfaceFacts {
        dialect: GatewayDialect::OpenAi,
        operation: GatewayOperation::ChatCompletions,
        input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
        cache_controls: &[],
        verified: &[VerifiedCombination::StreamedParallelChatTools],
    },
    InterfaceFacts {
        dialect: GatewayDialect::GeminiGenerateContent,
        operation: GatewayOperation::ChatCompletions,
        input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
        cache_controls: &[],
        verified: &[],
    },
];

/// Every reviewed model, each bound to its built-in provider and exact
/// identifier.
///
/// The one source routing enforces and discovery publishes. A model or
/// combination absent here is unknown, which never enables a translation.
const MODEL_FACTS: [ModelFacts; 8] = [
    ModelFacts {
        provider: "anthropic",
        model: "claude-sonnet-4-6",
        // Anthropic pins dateless identifiers from the 4.6 generation on.
        revision: Some("claude-sonnet-4-6"),
        context_tokens: Some(1_000_000),
        max_output_tokens: Some(128_000),
        interfaces: &[
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::ChatCompletions,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[],
                verified: &[
                    VerifiedCombination::StreamedChatTools,
                    VerifiedCombination::JsonSchema,
                ],
            },
            InterfaceFacts {
                dialect: GatewayDialect::AnthropicMessages,
                operation: GatewayOperation::ChatCompletions,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[GatewayCacheControl::CacheControlMarkers],
                verified: &[],
            },
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::Responses,
                input_modalities: &[GatewayInputModality::Text],
                cache_controls: &[],
                verified: &[VerifiedCombination::StatelessResponses],
            },
        ],
    },
    ModelFacts {
        provider: "openai",
        model: "gpt-5.4",
        // The identifier names whichever dated snapshot OpenAI points it at.
        revision: None,
        context_tokens: Some(1_050_000),
        max_output_tokens: Some(128_000),
        interfaces: &[
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::ChatCompletions,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[GatewayCacheControl::PromptCacheKey],
                verified: GPT_5_4,
            },
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::Responses,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[GatewayCacheControl::PromptCacheKey],
                verified: GPT_5_4,
            },
        ],
    },
    ModelFacts {
        provider: "gemini",
        model: "gemini-3.5-flash",
        // Google does not document the identifier as pinned to one revision.
        revision: None,
        context_tokens: Some(1_048_576),
        max_output_tokens: Some(65_536),
        interfaces: GOOGLE_INTERFACES,
    },
    ModelFacts {
        provider: "vertex",
        model: "gemini-3.5-flash",
        revision: None,
        context_tokens: Some(1_048_576),
        max_output_tokens: Some(65_536),
        interfaces: GOOGLE_INTERFACES,
    },
    ModelFacts {
        provider: "jev",
        model: "jev-1.16.0",
        revision: Some("jev-1.16.0"),
        context_tokens: None,
        max_output_tokens: None,
        interfaces: &[
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::ChatCompletions,
                input_modalities: &[GatewayInputModality::Text],
                cache_controls: &[],
                verified: &[VerifiedCombination::KeyedQuestions],
            },
            InterfaceFacts {
                dialect: GatewayDialect::JevSystemone,
                operation: GatewayOperation::SystemOne,
                input_modalities: &[GatewayInputModality::Text],
                cache_controls: &[],
                verified: &[VerifiedCombination::KeyedQuestions],
            },
        ],
    },
    ModelFacts {
        provider: "builtin:deepseek",
        model: "deepseek-flash",
        // DeepSeek moves the identifier to each new release.
        revision: None,
        context_tokens: Some(1_000_000),
        max_output_tokens: Some(393_216),
        interfaces: &[
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::ChatCompletions,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[],
                verified: &[VerifiedCombination::StreamedNativeTools],
            },
            InterfaceFacts {
                dialect: GatewayDialect::OpenAi,
                operation: GatewayOperation::Responses,
                input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
                cache_controls: &[],
                verified: &[VerifiedCombination::StreamedNativeTools],
            },
        ],
    },
    ModelFacts {
        provider: "builtin:mistral",
        model: "mistral-large-4-0",
        // Mistral does not document the identifier as pinned to one revision.
        revision: None,
        context_tokens: Some(1_000_000),
        max_output_tokens: None,
        interfaces: &[InterfaceFacts {
            dialect: GatewayDialect::OpenAi,
            operation: GatewayOperation::ChatCompletions,
            input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
            cache_controls: &[GatewayCacheControl::PromptCacheKey],
            verified: &[
                VerifiedCombination::Text,
                VerifiedCombination::StreamedText,
                VerifiedCombination::StreamedNativeTools,
            ],
        }],
    },
    ModelFacts {
        provider: "builtin:meta",
        model: "muse-spark-1.3",
        // Meta does not document the identifier as pinned to one revision.
        revision: None,
        context_tokens: Some(1_048_576),
        max_output_tokens: None,
        interfaces: &[InterfaceFacts {
            dialect: GatewayDialect::OpenAi,
            operation: GatewayOperation::ChatCompletions,
            input_modalities: &[GatewayInputModality::Text, GatewayInputModality::Image],
            cache_controls: &[GatewayCacheControl::PromptCacheKey],
            verified: &[VerifiedCombination::Text, VerifiedCombination::StreamedText],
        }],
    },
];

/// Google Cloud project or location segment used by the Vertex adapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct VertexLocation(String);

impl VertexLocation {
    /// Builds a validated Vertex project or location segment.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayContractError`] unless `value` is 1..=128 ASCII
    /// alphanumerics, `-`, or `_`.
    pub fn new(value: &str) -> Result<Self, GatewayContractError> {
        let valid = !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(GatewayContractError::new(
                "adapter.vertex",
                "project and location must be 1..=128 ASCII alphanumerics, '-' or '_'",
            ))
        }
    }

    /// Borrows the segment.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for VertexLocation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(serde::de::Error::custom)
    }
}

/// Authentication the gateway presents to an upstream provider.
///
/// Unrelated to the caller's Wyrd access token, which is never forwarded. The
/// header value is built from the referenced tenant credential at call time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuth {
    /// No upstream authentication.
    None,
    /// `Authorization: Bearer <credential>`.
    Bearer {
        /// Tenant credential supplying the bearer value.
        credential: ProviderCredentialName,
    },
    /// A named API-key header carrying the credential.
    ApiKeyHeader {
        /// Validated non-reserved HTTP field name.
        header: ProviderAuthHeader,
        /// Tenant credential supplying the header value.
        credential: ProviderCredentialName,
    },
}

impl ProviderAuth {
    /// Credential this authentication references, if any.
    #[must_use]
    pub const fn credential(&self) -> Option<&ProviderCredentialName> {
        match self {
            Self::None => None,
            Self::Bearer { credential } | Self::ApiKeyHeader { credential, .. } => Some(credential),
        }
    }
}

/// HTTP field name for an upstream API-key header.
///
/// Stored lowercase. Authorization, proxy, host, forwarding, connection,
/// framing, cookie, and Wyrd-owned headers are rejected so a tenant cannot
/// forward or forge security-sensitive upstream headers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct ProviderAuthHeader(String);

impl ProviderAuthHeader {
    /// Builds a validated, lowercased header name.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayContractError`] for field `auth.header` when `value` is
    /// not a 1..=128 byte RFC 9110 token or names a reserved header.
    pub fn new(value: &str) -> Result<Self, GatewayContractError> {
        let token = !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
        if !token {
            return Err(GatewayContractError::new(
                "auth.header",
                "must be a valid HTTP field name",
            ));
        }
        let lower = value.to_ascii_lowercase();
        if RESERVED_HEADERS.contains(&lower.as_str())
            || RESERVED_HEADER_PREFIXES
                .iter()
                .any(|prefix| lower.starts_with(prefix))
        {
            return Err(GatewayContractError::new(
                "auth.header",
                "names a reserved or security-sensitive header",
            ));
        }
        Ok(Self(lower))
    }

    /// Borrows the lowercase header name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ProviderAuthHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(serde::de::Error::custom)
    }
}

/// Who may invoke a deployment beyond its administrators.
///
/// Neither value permits anonymous inference: every call still needs a
/// `gateway:invoke` grant of its effective subject. `Open` admits the
/// unscoped `all` grant; `Granted` admits only a grant naming the deployment
/// or one of its exact models.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeploymentAccess {
    /// Any subject holding a covering `gateway:invoke` grant, including `all`.
    #[default]
    Open,
    /// Only subjects holding a deployment- or model-scoped grant covering it.
    Granted,
}

/// One named tenant inference target.
///
/// Callers address it as `<name>/<model>`; the name selects exactly this
/// adapter and credential binding. The same shape is the `PUT` body and the
/// redacted read view because it carries no secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderDeployment {
    /// Tenant-unique deployment name, the first segment of every address.
    pub name: ProviderDeploymentName,
    /// Upstream protocol family.
    pub adapter: ProviderAdapter,
    /// Upstream authentication.
    pub auth: ProviderAuth,
    /// Models callers may address; absent applies no Wyrd allowlist, which
    /// promises neither upstream entitlement nor model existence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ModelId>>,
    /// Operations narrowing what the adapter serves; absent permits every
    /// adapter-supported operation. Never inferred by probing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<BTreeSet<GatewayOperation>>,
    /// Who may invoke the deployment.
    #[serde(default)]
    pub access: DeploymentAccess,
}

impl ProviderDeployment {
    /// Rejects a deployment this release may not store, or whose model
    /// allowlist or capabilities are invalid.
    ///
    /// The adapter must be [enabled](ProviderAdapter::enabled), and `DeepSeek`,
    /// Mistral and Meta authenticated by bearer, the only way they read a key.
    /// A present `models` list must be nonempty and unique, and a present
    /// `capabilities` set nonempty with every operation one the adapter
    /// [serves](ProviderAdapter::serves). Credential existence, tenancy, and
    /// provider matching are enforced by the server against persisted
    /// credentials.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayContractError`] naming `adapter`, `auth`, `models` or
    /// `capabilities` for the violated rule.
    pub fn validate(&self) -> Result<(), GatewayContractError> {
        if !self.adapter.enabled() {
            return Err(GatewayContractError::new(
                "adapter",
                "is a built-in provider this release does not enable",
            ));
        }
        if matches!(
            self.adapter,
            ProviderAdapter::DeepSeek | ProviderAdapter::Mistral | ProviderAdapter::Meta
        ) && !matches!(self.auth, ProviderAuth::Bearer { .. })
        {
            return Err(GatewayContractError::new(
                "auth",
                "must be a bearer credential, the only key this provider reads",
            ));
        }
        if let Some(models) = &self.models {
            if models.is_empty() {
                return Err(GatewayContractError::new(
                    "models",
                    "must be omitted or list at least one model",
                ));
            }
            if models.iter().collect::<BTreeSet<_>>().len() != models.len() {
                return Err(GatewayContractError::new(
                    "models",
                    "must not list a model twice",
                ));
            }
        }
        if let Some(capabilities) = &self.capabilities {
            if capabilities.is_empty() {
                return Err(GatewayContractError::new(
                    "capabilities",
                    "must be omitted or declare at least one operation",
                ));
            }
            if capabilities
                .iter()
                .any(|operation| !self.adapter.serves(*operation))
            {
                return Err(GatewayContractError::new(
                    "capabilities",
                    "declares an operation the adapter does not serve",
                ));
            }
        }
        Ok(())
    }

    /// Whether the deployment serves `operation`: its adapter carries it and
    /// any declared capabilities include it.
    #[must_use]
    pub fn serves(&self, operation: GatewayOperation) -> bool {
        self.adapter.serves(operation)
            && self
                .capabilities
                .as_ref()
                .is_none_or(|capabilities| capabilities.contains(&operation))
    }

    /// Whether callers may address `model` on this deployment: true unless
    /// a declared allowlist omits it.
    #[must_use]
    pub fn permits(&self, model: &ModelId) -> bool {
        self.models
            .as_ref()
            .is_none_or(|models| models.contains(model))
    }

    /// Reviewed facts of exactly `model` on the deployment's built-in
    /// provider, or `None` when the deployment does not permit the model or
    /// this release reviewed none.
    #[must_use]
    pub fn facts(&self, model: &ModelId) -> Option<&'static ModelFacts> {
        let provider = self.adapter.builtin_provider()?;
        if !self.permits(model) {
            return None;
        }
        MODEL_FACTS
            .iter()
            .find(|facts| facts.provider == provider && facts.model == model.as_str())
    }

    /// Whether this release verified `combination` for exactly `model` on the
    /// deployment's built-in provider and the deployment permits that model.
    ///
    /// Only a request that needs a translation consults it; a request already
    /// in the provider's own dialect passes through without a claim here.
    #[must_use]
    pub fn verified(&self, model: &ModelId, combination: VerifiedCombination) -> bool {
        self.facts(model).is_some_and(|facts| {
            facts
                .interfaces
                .iter()
                .any(|interface| interface.verified.contains(&combination))
        })
    }
}

/// `POST /v1/tenants/{tenantKey}/admin/gateway/provider-deployments` body: credentials and the
/// deployments that use them, committed together or not at all.
///
/// Every named resource is upserted; resources absent from the body are
/// untouched. A deployment may reference a submitted credential or one the
/// tenant already holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderDeploymentsApply {
    /// Credentials to create or rotate; every one must be referenced by a
    /// submitted deployment. Omitted means none.
    #[serde(default)]
    pub credentials: Vec<ProviderCredentialWrite>,
    /// Deployments to create or replace, in response order; nonempty.
    pub deployments: Vec<ProviderDeployment>,
}

impl ProviderDeploymentsApply {
    /// Rejects a document whose shape cannot be applied as one unit.
    ///
    /// `deployments` must be nonempty, credential and deployment names unique,
    /// every deployment and credential individually valid
    /// ([`ProviderDeployment::validate`], [`ProviderCredentialWrite::validate`]),
    /// and every submitted credential referenced by a submitted deployment.
    /// Credential existence, sources, and provider matching are enforced by
    /// the server.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayContractError`] naming the offending `deployments[i]`
    /// or `credentials[i]` field.
    pub fn validate(&self) -> Result<(), GatewayContractError> {
        if self.deployments.is_empty() {
            return Err(GatewayContractError::new(
                "deployments",
                "must list at least one deployment",
            ));
        }
        let mut names = BTreeSet::new();
        for (index, deployment) in self.deployments.iter().enumerate() {
            if !names.insert(&deployment.name) {
                return Err(GatewayContractError::new(
                    format!("deployments[{index}].name"),
                    "repeats an earlier deployment name",
                ));
            }
            deployment.validate().map_err(|error| {
                GatewayContractError::new(
                    format!("deployments[{index}].{}", error.field),
                    error.reason,
                )
            })?;
        }
        let referenced: BTreeSet<_> = self
            .deployments
            .iter()
            .filter_map(|deployment| deployment.auth.credential())
            .collect();
        let mut names = BTreeSet::new();
        for (index, credential) in self.credentials.iter().enumerate() {
            if !names.insert(&credential.name) {
                return Err(GatewayContractError::new(
                    format!("credentials[{index}].name"),
                    "repeats an earlier credential name",
                ));
            }
            if !referenced.contains(&credential.name) {
                return Err(GatewayContractError::new(
                    format!("credentials[{index}].name"),
                    "is not referenced by a submitted deployment",
                ));
            }
            credential.validate().map_err(|error| {
                GatewayContractError::new(
                    format!("credentials[{index}].{}", error.field),
                    error.reason,
                )
            })?;
        }
        Ok(())
    }
}

/// `POST /v1/tenants/{tenantKey}/admin/gateway/provider-deployments` response: the committed
/// resources, never secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderDeploymentsApplied {
    /// Redacted views of the submitted credentials, in request order.
    pub credentials: Vec<ProviderCredentialView>,
    /// Submitted deployments, in request order.
    pub deployments: Vec<ProviderDeployment>,
}

#[cfg(test)]
mod tests {
    use super::{
        DeploymentAccess, ProviderAuthHeader, ProviderDeployment, ProviderDeploymentsApply,
        VerifiedCombination,
    };
    use crate::gateway::GatewayOperation;
    use crate::ids::{ModelId, ProviderId};
    use serde_json::json;

    /// Decodes one deployment document.
    ///
    /// # Panics
    /// Panics when `value` is not a valid deployment.
    fn decode(value: serde_json::Value) -> ProviderDeployment {
        serde_json::from_value(value).expect("deployment decodes")
    }

    /// Proves the minimal shape defaults to open, unrestricted, and every
    /// adapter operation, and the full shape round-trips exactly.
    ///
    /// # Panics
    /// Panics when a shape does not decode, defaults otherwise, or does not
    /// round-trip.
    #[test]
    fn deployment_round_trips_minimal_and_full_shapes() {
        let minimal = decode(json!({
            "name": "openai-primary",
            "adapter": "openai",
            "auth": {"bearer": {"credential": "openai-key"}},
        }));
        minimal.validate().expect("valid");
        assert_eq!(minimal.access, DeploymentAccess::Open);
        assert!(minimal.permits(&ModelId::new("any/model").expect("model")));
        assert!(minimal.serves(GatewayOperation::Embeddings));
        assert_eq!(
            serde_json::to_value(&minimal).expect("encodes"),
            json!({
                "name": "openai-primary",
                "adapter": "openai",
                "auth": {"bearer": {"credential": "openai-key"}},
                "access": "open",
            })
        );
        let full = json!({
            "name": "support-gateway",
            "adapter": {"openai_compatible": {"base_url": "https://gateway.example/v1"}},
            "auth": {"api_key_header": {"header": "x-api-key", "credential": "external-key"}},
            "models": ["gpt-4o", "org/model-v3"],
            "capabilities": ["chat_completions"],
            "access": "granted",
        });
        let parsed = decode(full.clone());
        parsed.validate().expect("valid");
        assert_eq!(serde_json::to_value(&parsed).expect("encodes"), full);
        assert!(parsed.permits(&ModelId::new("org/model-v3").expect("model")));
        assert!(!parsed.permits(&ModelId::new("gpt-4.1").expect("model")));
        assert!(!parsed.serves(GatewayOperation::Embeddings));
    }

    /// Proves the removed single-model and weight fields, unknown adapters,
    /// unknown fields, and reserved headers fail at decode.
    ///
    /// # Panics
    /// Panics when an invalid shape decodes.
    #[test]
    fn invalid_shapes_fail_at_decode() {
        let base = json!({"name": "primary", "adapter": "openai", "auth": "none"});
        for (field, value) in [
            ("model", json!({"provider": "openai", "model": "gpt-4o"})),
            ("routing_weight", json!(1)),
            ("status", json!("active")),
            ("access", json!("public")),
        ] {
            let mut document = base.clone();
            document[field] = value;
            assert!(
                serde_json::from_value::<ProviderDeployment>(document).is_err(),
                "{field}"
            );
        }
        let mut bedrock = base;
        bedrock["adapter"] = json!("bedrock");
        assert!(serde_json::from_value::<ProviderDeployment>(bedrock).is_err());
        for reserved in [
            "Authorization",
            "X-Forwarded-For",
            "host",
            "Proxy-Foo",
            "bad header",
        ] {
            assert!(ProviderAuthHeader::new(reserved).is_err(), "{reserved}");
        }
    }

    /// Proves present allowlists and capability sets must be nonempty, unique,
    /// and served by the adapter.
    ///
    /// # Panics
    ///
    /// Panics when an invalid list validates or a valid one fails.
    #[test]
    fn allowlists_and_capabilities_are_validated() {
        let with = |field: &str, value: serde_json::Value, adapter: serde_json::Value| {
            let mut document = json!({"name": "primary", "adapter": adapter, "auth": "none"});
            document[field] = value;
            decode(document).validate().map_err(|error| error.field)
        };
        assert_eq!(
            with("models", json!([]), json!("openai")),
            Err("models".to_owned())
        );
        assert_eq!(
            with("models", json!(["gpt-4o", "gpt-4o"]), json!("openai")),
            Err("models".to_owned())
        );
        assert_eq!(
            with("capabilities", json!([]), json!("openai")),
            Err("capabilities".to_owned())
        );
        assert_eq!(
            with("capabilities", json!(["embeddings"]), json!("anthropic")),
            Err("capabilities".to_owned()),
            "anthropic serves no embeddings"
        );
        assert_eq!(
            with("capabilities", json!(["system_one"]), json!("openai")),
            Err("capabilities".to_owned()),
            "only Jev serves systemone questions"
        );
        assert_eq!(
            with(
                "capabilities",
                json!(["system_one", "chat_completions"]),
                json!("jev")
            ),
            Ok(())
        );
        let jev = decode(json!({"name": "jev", "adapter": "jev", "auth": "none"}));
        assert!(jev.serves(GatewayOperation::SystemOne));
        assert!(!jev.serves(GatewayOperation::Embeddings));
        assert!(!jev.serves(GatewayOperation::Decisions));
        for adapter in ["openai", "anthropic"] {
            assert_eq!(
                with("capabilities", json!(["decisions"]), json!(adapter)),
                Err("capabilities".to_owned()),
                "{adapter} serves no Decisions"
            );
        }
        let gemini = decode(json!({"name": "gemini", "adapter": "gemini", "auth": "none"}));
        assert!(gemini.serves(GatewayOperation::Decisions));
        assert!(!gemini.serves(GatewayOperation::SystemOne));
    }

    /// Proves a verified combination holds only for its exact provider and
    /// model, whatever the deployment is named, and never past an allowlist.
    /// Each Google channel is its own provider, and neither has the parallel
    /// switch the full combination includes.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or another target counts as verified.
    #[test]
    fn verified_combinations_bind_one_provider_and_exact_model() {
        let compatible = json!({"openai_compatible": {"base_url": "https://example.com/v1"}});
        let vertex = json!({"vertex": {"project": "acme", "location": "global"}});
        for (adapter, models, model, verified) in [
            (json!("gemini"), json!(null), "gemini-3.5-flash", true),
            (vertex.clone(), json!(null), "gemini-3.5-flash", true),
            (json!("gemini"), json!(null), "gemini-3.6-flash", false),
            (vertex.clone(), json!(["other"]), "gemini-3.5-flash", false),
            (json!("anthropic"), json!(null), "gemini-3.5-flash", false),
            (json!("anthropic"), json!(null), "claude-sonnet-4-6", true),
            (json!("anthropic"), json!(null), "claude-sonnet-4-5", false),
            (
                json!("anthropic"),
                json!(null),
                "claude-sonnet-4-6-x",
                false,
            ),
            (
                json!("anthropic"),
                json!(["other"]),
                "claude-sonnet-4-6",
                false,
            ),
            (json!("gemini"), json!(null), "claude-sonnet-4-6", false),
            (compatible, json!(null), "claude-sonnet-4-6", false),
        ] {
            let target = decode(
                json!({"name": "anthropic", "adapter": adapter, "auth": "none", "models": models}),
            );
            let google = adapter == json!("gemini") || adapter == vertex;
            for (combination, holds) in [
                (VerifiedCombination::StreamedChatTools, verified && !google),
                (
                    VerifiedCombination::StreamedParallelChatTools,
                    verified && google,
                ),
            ] {
                assert_eq!(
                    target.verified(&ModelId::new(model).expect("model"), combination),
                    holds,
                    "{adapter} {models} {model} {combination:?}"
                );
            }
        }
    }

    /// Proves credential-provider matching follows the adapter, never the
    /// deployment name: built-ins need their reserved identity and
    /// compatible adapters a non-reserved one.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or matching follows another rule.
    #[test]
    fn credential_provider_follows_the_adapter() {
        let provider = |name: &str| ProviderId::new(name).expect("provider");
        let adapter = |value: serde_json::Value| {
            decode(json!({"name": "anything", "adapter": value, "auth": "none"})).adapter
        };
        let openai = adapter(json!("openai"));
        assert!(openai.accepts_credential_provider(&provider("openai")));
        assert!(!openai.accepts_credential_provider(&provider("external")));
        let vertex = adapter(json!({"vertex": {"project": "proj-1", "location": "us-central1"}}));
        assert!(vertex.accepts_credential_provider(&provider("vertex")));
        let compatible =
            adapter(json!({"openai_compatible": {"base_url": "https://example.com/v1"}}));
        assert!(compatible.accepts_credential_provider(&provider("external")));
        for reserved in ["openai", "jev", "gemini"] {
            assert!(!compatible.accepts_credential_provider(&provider(reserved)));
        }
    }

    /// Proves each enabled `builtin:` supplier is written with its own identity
    /// alone and a bearer, serves its operations and nothing else, and takes no
    /// URL, while a tenant's own credential of the same name stays with its
    /// compatible endpoint.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or a pairing, operation or refusal
    /// differs.
    #[test]
    fn enabled_built_ins_are_written_beside_custom_providers_of_their_names() {
        use GatewayOperation::{
            Audio, Batches, ChatCompletions, Decisions, Embeddings, Images, Responses, SystemOne,
        };

        let provider = |name: &str| ProviderId::new(name).expect("provider");
        let names = ["deepseek", "mistral", "meta"];
        let compatible = json!({"openai_compatible": {"base_url": "https://example.com/v1"}});
        let own = decode(json!({"name": "own", "adapter": compatible, "auth": "none"})).adapter;
        for name in names {
            let document = json!({"name": name, "adapter": name,
                "auth": {"bearer": {"credential": "a-key"}}, "access": "open"});
            let built_in = decode(document.clone());
            built_in.validate().expect("the built-in is written");
            assert_eq!(serde_json::to_value(&built_in).expect("encodes"), document);
            let header = json!({"api_key_header": {"header": "x-api-key", "credential": "a-key"}});
            for auth in [header, json!("none")] {
                let other = json!({"name": name, "adapter": name, "auth": auth});
                let refused = decode(other).validate().expect_err("only a bearer is read");
                assert_eq!(refused.field, "auth", "{name}");
            }
            for other in ["deepseek", "mistral", "meta", "grok"] {
                let identity = provider(&format!("builtin:{other}"));
                let accepted = built_in.adapter.accepts_credential_provider(&identity);
                assert_eq!(accepted, name == other, "{name} {other}");
                assert!(!own.accepts_credential_provider(&identity), "{other}");
            }
            let custom = provider(name);
            assert!(!built_in.adapter.accepts_credential_provider(&custom));
            assert!(own.accepts_credential_provider(&custom));
            let served: &[_] = match name {
                "deepseek" => &[ChatCompletions, Responses],
                _ => &[ChatCompletions],
            };
            for operation in [
                ChatCompletions,
                Responses,
                Embeddings,
                Images,
                Audio,
                Batches,
                SystemOne,
                Decisions,
            ] {
                let expected = served.contains(&operation);
                assert_eq!(built_in.serves(operation), expected, "{name} {operation:?}");
            }
            let addressed = json!({"name": "new", "auth": "none",
                "adapter": {name: {"base_url": "https://example.com/v1"}}});
            assert!(serde_json::from_value::<ProviderDeployment>(addressed).is_err());
        }
    }

    /// Proves each built-in this release only reads pairs with its `builtin:`
    /// identity alone, takes no URL, serves nothing, and is refused in every
    /// write document, while a tenant's own provider of the same name stays
    /// with its compatible endpoint.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or a pairing, operation or refusal
    /// differs.
    #[test]
    fn inactive_adapters_match_their_identity_and_are_refused() {
        let provider = |name: &str| ProviderId::new(name).expect("provider");
        let names = ["grok"];
        let identity = |name: &str| provider(&format!("builtin:{name}"));
        let compatible = json!({"openai_compatible": {"base_url": "https://example.com/v1"}});
        let compatible = decode(json!({"name": "own", "adapter": compatible, "auth": "none"}));
        for name in names {
            let document = json!({"name": "new", "adapter": name,
                "auth": {"bearer": {"credential": "a-key"}}, "access": "open"});
            let stored = decode(document.clone());
            assert_eq!(serde_json::to_value(&stored).expect("encodes"), document);
            for other in names {
                let accepted = stored.adapter.accepts_credential_provider(&identity(other));
                assert_eq!(accepted, name == other, "{name} {other}");
            }
            assert!(!stored.adapter.accepts_credential_provider(&provider(name)));
            let own = &compatible.adapter;
            assert!(own.accepts_credential_provider(&provider(name)));
            assert!(!own.accepts_credential_provider(&identity(name)));
            assert!(!stored.serves(GatewayOperation::ChatCompletions));
            assert!(!stored.serves(GatewayOperation::Responses));
            assert_eq!(stored.validate().expect_err("read only").field, "adapter");

            let refused = |document: serde_json::Value| {
                let apply: ProviderDeploymentsApply =
                    serde_json::from_value(document).expect("apply decodes");
                apply.validate().expect_err("read only").field
            };
            assert_eq!(
                refused(json!({"deployments": [document]})),
                "deployments[0].adapter"
            );
            let credential = json!({"name": "a-key", "provider": identity(name),
                "source": {"managed_secret": {"secret": "sk-test"}}});
            let openai = json!({"name": "openai", "adapter": "openai",
                "auth": {"bearer": {"credential": "a-key"}}});
            assert_eq!(
                refused(json!({"credentials": [credential], "deployments": [openai]})),
                "credentials[0].provider"
            );
            let addressed = json!({"name": "new", "auth": "none",
                "adapter": {name: {"base_url": "https://example.com/v1"}}});
            assert!(serde_json::from_value::<ProviderDeployment>(addressed).is_err());
        }
    }

    /// Proves an apply document refuses an empty deployment list, repeated
    /// names, an invalid deployment, and an unreferenced credential, and
    /// accepts deployments referencing submitted or existing credentials.
    ///
    /// # Panics
    /// Panics when a document decodes unexpectedly or validation disagrees.
    #[test]
    fn apply_document_requires_unique_referenced_resources() {
        let credential = json!({
            "name": "openai-key", "provider": "openai",
            "source": {"managed_secret": {"secret": "sk-test"}},
        });
        let deployment = |name: &str, credential: &str| json!({"name": name, "adapter": "openai", "auth": {"bearer": {"credential": credential}}});
        let field = |value: serde_json::Value| {
            serde_json::from_value::<ProviderDeploymentsApply>(value)
                .expect("apply decodes")
                .validate()
                .map_err(|error| error.field)
        };
        assert_eq!(
            field(
                json!({"credentials": [credential], "deployments": [deployment("openai", "openai-key"), deployment("other", "existing-key")]})
            ),
            Ok(())
        );
        assert_eq!(
            field(json!({"deployments": [deployment("openai", "existing-key")]})),
            Ok(())
        );
        assert_eq!(
            field(json!({"deployments": []})),
            Err("deployments".to_owned())
        );
        assert_eq!(
            field(
                json!({"deployments": [deployment("openai", "key-one"), deployment("openai", "key-two")]})
            ),
            Err("deployments[1].name".to_owned())
        );
        assert_eq!(
            field(
                json!({"deployments": [{"name": "openai", "adapter": "openai", "auth": {"bearer": {"credential": "key-one"}}, "models": []}]})
            ),
            Err("deployments[0].models".to_owned())
        );
        assert_eq!(
            field(
                json!({"credentials": [credential], "deployments": [deployment("openai", "existing-key")]})
            ),
            Err("credentials[0].name".to_owned())
        );
        assert_eq!(
            field(
                json!({"credentials": [credential, credential], "deployments": [deployment("openai", "openai-key")]})
            ),
            Err("credentials[1].name".to_owned())
        );
    }
}
