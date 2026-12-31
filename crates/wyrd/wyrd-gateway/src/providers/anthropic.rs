//! Anthropic: `x-api-key` authentication and the Messages protocol.

use skald_providers::AnthropicClient;
use skald_providers::auth::AnthropicAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::ProviderAuth;

use super::Connection;
use crate::protocols::Wire;

/// A deployment served by Anthropic.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Anthropic {
    /// Whether the deployment uses an `x-api-key` header, the only style
    /// Anthropic accepts.
    accepted: bool,
}

impl Anthropic {
    /// Catalog provider id of Anthropic models.
    pub(super) const CATALOG_ID: &'static str = "anthropic";

    /// Every served operation speaks Messages.
    pub(super) const PROTOCOL: Wire = Wire::Anthropic;

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(
                auth,
                ProviderAuth::ApiKeyHeader { header, .. } if header.as_str() == "x-api-key"
            ),
        }
    }

    /// Whether `anthropic` Prompts may target Anthropic.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        matches!(prompt, ProviderName::Anthropic)
    }

    /// Authenticates an Anthropic client for one attempt over `connection`.
    ///
    /// The client sends the call's approved betas and Skald's own version
    /// header, never a caller header.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<AnthropicClient> {
        if !self.accepted {
            return None;
        }
        let auth = AnthropicAuth::new(connection.key()?);
        let auth = match connection.base {
            Some(base) => auth.with_base_url(base),
            None => auth,
        };
        let auth = match connection.betas.header() {
            Some(betas) => auth.with_betas(betas),
            None => auth,
        };
        Some(AnthropicClient::with_transport(
            auth,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
