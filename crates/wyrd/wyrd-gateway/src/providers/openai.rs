//! `OpenAI`: bearer authentication, its own catalog prices, and the `OpenAI`
//! protocols.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::{GatewayOperation, ProviderAuth};

use super::Connection;
use crate::protocols::Wire;

/// A deployment served by `OpenAI` itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OpenAi {
    /// Whether the deployment uses bearer authentication, the only style
    /// `OpenAI` accepts.
    accepted: bool,
}

impl OpenAi {
    /// Catalog provider id of `OpenAI` models.
    pub(super) const CATALOG_ID: &'static str = "openai";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// Responses streams its own events; every other served operation shares
    /// the `OpenAI` protocol. The operations `OpenAI` does not serve are
    /// listed so that a new operation needs a decision here.
    pub(super) const fn protocol(operation: GatewayOperation) -> Wire {
        match operation {
            GatewayOperation::Responses => Wire::OpenAiResponses,
            GatewayOperation::Embeddings => Wire::OpenAiEmbeddings,
            GatewayOperation::Images | GatewayOperation::Audio => Wire::OpenAiMedia,
            GatewayOperation::ChatCompletions
            | GatewayOperation::Batches
            | GatewayOperation::SystemOne
            | GatewayOperation::Decisions => Wire::OpenAi,
        }
    }

    /// Whether `openai` and custom Prompts may target `OpenAI`.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        matches!(prompt, ProviderName::OpenAi | ProviderName::Custom(_))
    }

    /// Authenticates an `OpenAI` client for one attempt over `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<OpenAiClient> {
        if !self.accepted {
            return None;
        }
        let auth = OpenAiAuth::new(connection.key()?);
        let auth = match connection.base {
            Some(base) => auth.with_base_url(base),
            None => auth,
        };
        Some(OpenAiClient::with_transport(
            auth,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
