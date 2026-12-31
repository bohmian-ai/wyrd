//! A tenant's own OpenAI-compatible endpoint: any authentication style, no
//! catalog price, and the protocols of `OpenAI`.

use reqwest::header::HeaderName;
use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use url::Url;
use wyrd_spec::gateway::{GatewayOperation, ProviderAuth};

use super::{Connection, OpenAi};
use crate::protocols::Wire;

/// A deployment served by the endpoint its tenant configured.
///
/// The base URL and key header name are parsed once here, so no attempt
/// parses them again.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Compatible {
    /// Base URL; `None` when the configured one does not parse, which refuses
    /// every attempt.
    endpoint: Option<Url>,
    /// Authentication style; `None` when the configured header name is not
    /// usable, which refuses every attempt.
    auth: Option<Style>,
}

/// How the endpoint authenticates a request, without the credential.
#[derive(Debug, PartialEq, Eq)]
enum Style {
    /// No authentication.
    Anonymous,
    /// Bearer authentication.
    Bearer,
    /// The credential in this header.
    Header(HeaderName),
}

impl Compatible {
    /// A compatible endpoint sets its own prices, so an `OpenAI` catalog price
    /// never applies even to a model of the same name.
    pub(super) const CATALOG_ID: Option<&'static str> = None;

    /// Binds a deployment at `base_url` authenticating with `auth`.
    pub(super) fn new(base_url: &str, auth: &ProviderAuth) -> Self {
        Self {
            endpoint: Url::parse(base_url).ok(),
            auth: match auth {
                ProviderAuth::None => Some(Style::Anonymous),
                ProviderAuth::Bearer { .. } => Some(Style::Bearer),
                ProviderAuth::ApiKeyHeader { header, .. } => {
                    HeaderName::from_bytes(header.as_str().as_bytes())
                        .ok()
                        .map(Style::Header)
                }
            },
        }
    }

    /// The parsed base URL, if usable.
    pub(crate) const fn endpoint(&self) -> Option<&Url> {
        self.endpoint.as_ref()
    }

    /// Compatible endpoints speak what `OpenAI` speaks.
    pub(super) const fn protocol(operation: GatewayOperation) -> Wire {
        OpenAi::protocol(operation)
    }

    /// Compatible endpoints answer the Prompts `OpenAI` answers.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        OpenAi::answers_prompt(prompt)
    }

    /// Authenticates an `OpenAI` client at this endpoint for one attempt over
    /// `connection`.
    ///
    /// Returns `None` when the connection has no base URL, so a tenant
    /// credential never reaches `OpenAI`'s public endpoint, when the header
    /// name is unusable, or when a needed credential is absent.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<OpenAiClient> {
        let auth = match self.auth.as_ref()? {
            Style::Anonymous => OpenAiAuth::unauthenticated(),
            Style::Bearer => OpenAiAuth::new(connection.key()?),
            Style::Header(name) => OpenAiAuth::with_key_header(name.clone(), connection.key()?),
        };
        Some(OpenAiClient::with_transport(
            auth.with_base_url(connection.base?),
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
