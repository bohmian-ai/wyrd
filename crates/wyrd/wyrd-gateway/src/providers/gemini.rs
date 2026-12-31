//! Google Gemini API: `x-goog-api-key` authentication, `GenerateContent`, and
//! Decisions, which no other provider serves.

use skald_providers::GoogleClient;
use skald_providers::auth::GoogleApiKeyAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::{GatewayOperation, ProviderAuth};

use super::Connection;
use crate::protocols::{IngressDialect, Wire};

/// A deployment served by the Gemini API.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gemini {
    /// Whether the deployment uses an `x-goog-api-key` header, the only style
    /// Gemini accepts.
    accepted: bool,
}

impl Gemini {
    /// Catalog provider id of Google models, shared with Vertex.
    pub(super) const CATALOG_ID: &'static str = "google";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(
                auth,
                ProviderAuth::ApiKeyHeader { header, .. } if header.as_str() == "x-goog-api-key"
            ),
        }
    }

    /// Decisions has its own protocol; every other served operation speaks
    /// `GenerateContent`. The operations Gemini does not serve are listed so
    /// that a new operation needs a decision here.
    pub(super) const fn protocol(operation: GatewayOperation) -> Wire {
        match operation {
            GatewayOperation::Decisions => Wire::GoogleDecisions,
            GatewayOperation::ChatCompletions
            | GatewayOperation::Responses
            | GatewayOperation::Embeddings
            | GatewayOperation::Images
            | GatewayOperation::Audio
            | GatewayOperation::Batches
            | GatewayOperation::SystemOne => Wire::Google,
        }
    }

    /// Gemini refuses a native Vertex body, although Vertex takes a native
    /// Gemini one.
    pub(super) const fn refuses(ingress: IngressDialect) -> bool {
        matches!(ingress, IngressDialect::VertexGenerateContent)
    }

    /// Whether `google` Prompts may target Gemini.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        matches!(prompt, ProviderName::Google)
    }

    /// Authenticates a Gemini client for one attempt over `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<GoogleClient> {
        if !self.accepted {
            return None;
        }
        let auth = GoogleApiKeyAuth::new(connection.key()?);
        let auth = match connection.base {
            Some(base) => auth.with_base_url(base),
            None => auth,
        };
        Some(GoogleClient::with_transport(
            auth,
            connection.model,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
