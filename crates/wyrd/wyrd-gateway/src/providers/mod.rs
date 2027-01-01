//! Provider bindings: every decision that depends on which supplier serves a
//! deployment.
//!
//! Each module owns one supplier: its endpoint, accepted authentication,
//! catalog price identity, the protocol each operation speaks, and any
//! restriction or variation only it needs. [`Provider`] binds a deployment to
//! its module when the tenant snapshot is prepared, so planning, preparation,
//! pricing, and dispatch read the same binding.
//!
//! A binding never decides which operations exist: that is
//! [`ProviderAdapter::serves`], which callers consult before asking for a
//! protocol. It holds no credential and no endpoint policy verdict; both
//! belong to one attempt.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

mod anthropic;
mod compatible;
mod deepseek;
mod gemini;
mod jev;
mod meta;
mod mistral;
mod openai;
mod vertex;

use skald_providers::auth::OpenAiAuth;
use skald_providers::{HttpTransport, OpenAiClient, RetryPolicy};
use skald_spec::ProviderName;
use url::Url;
use wyrd_spec::gateway::{GatewayOperation, ProviderAdapter, ProviderDeployment};

use crate::credential::ProviderSecret;
use crate::protocols::anthropic::AnthropicBetas;
use crate::protocols::{IngressDialect, UnsupportedRequest, Wire};
use crate::request::RequestJson;

use anthropic::Anthropic;
use compatible::Compatible;
use deepseek::DeepSeek;
use gemini::Gemini;
use jev::Jev;
use meta::Meta;
use mistral::Mistral;
use openai::OpenAi;
use vertex::Vertex;

/// Base URL overrides of the built-in adapters.
///
/// `None` keeps the adapter's own endpoint, which production uses. `DeepSeek`,
/// Mistral and Meta supply their own fixed HTTPS base URL, never the default of
/// the Skald client they share; the other built-ins use their Skald client's.
/// Tests and local development point the built-ins at local provider fixtures, the latter through the server's non-production
/// `[gateway.endpoints]` configuration. OpenAI-compatible deployments always
/// use their own declared base URL.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuiltinEndpoints {
    /// `OpenAI` API base, including its `/v1` segment.
    pub openai: Option<Url>,
    /// Anthropic API base.
    pub anthropic: Option<Url>,
    /// Gemini API base.
    pub gemini: Option<Url>,
    /// Vertex AI base; `None` selects the regional endpoint of each
    /// deployment's location.
    pub vertex: Option<Url>,
    /// TypeSafe API base, without the `/v1` segment.
    pub jev: Option<Url>,
    /// `DeepSeek` API base, which has no `/v1` segment.
    pub deepseek: Option<Url>,
    /// Mistral API base, including its `/v1` segment.
    pub mistral: Option<Url>,
    /// Meta API base, including its `/v1` segment.
    pub meta: Option<Url>,
}

/// The supplier one deployment is bound to, with its non-secret
/// configuration.
///
/// The set is closed, so a new supplier fails to compile until every choice
/// below is made for it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    /// `OpenAI` itself.
    OpenAi(OpenAi),
    /// Anthropic.
    Anthropic(Anthropic),
    /// Google Gemini API.
    Gemini(Gemini),
    /// Google Vertex AI.
    Vertex(Vertex),
    /// TypeSafe Jev.
    Jev(Jev),
    /// `DeepSeek`.
    DeepSeek(DeepSeek),
    /// Mistral.
    Mistral(Mistral),
    /// Meta.
    Meta(Meta),
    /// A tenant's own OpenAI-compatible endpoint.
    Compatible(Compatible),
    /// A built-in supplier this release reads but does not enable.
    ///
    /// Binding it keeps the rest of its tenant's snapshot usable. Its adapter
    /// serves no operation, so no call is planned on it, and it has no
    /// destination, client or price should one reach dispatch.
    Inactive,
}

/// Where a provider's requests go, before the endpoint policy screens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination<'a> {
    /// The provider's public endpoint, which its Skald client knows.
    Public,
    /// A configured base URL, which the endpoint policy must admit.
    Configured(&'a Url),
}

impl<'a> From<Option<&'a Url>> for Destination<'a> {
    /// The destination of a built-in provider: its override `url`, if any.
    fn from(url: Option<&'a Url>) -> Self {
        url.map_or(Self::Public, Self::Configured)
    }
}

/// What one attempt adds to a binding to build its Skald client.
///
/// Built after the endpoint policy admitted the destination and dropped once
/// the client exists, so a credential never outlives its attempt here.
///
/// No network client is built from it: a binding only pairs the attempt's
/// credential with a handle to the pooled transport composed at startup. The
/// pair is not reused, because an authenticated client must never serve
/// another tenant or outlive a rotated credential.
pub(crate) struct Connection<'a> {
    /// Screened base URL without a trailing slash; `None` uses the provider's
    /// public endpoint.
    pub(crate) base: Option<&'a str>,
    /// The attempt's resolved credential.
    pub(crate) credential: Option<&'a ProviderSecret>,
    /// Native model, for clients that carry it in the request path.
    pub(crate) model: &'a str,
    /// Pooled transport shared by every attempt.
    pub(crate) transport: &'a HttpTransport,
    /// Retry policy of the client.
    pub(crate) retry: &'a RetryPolicy,
    /// Beta capabilities a native Messages call enables; only Anthropic reads
    /// them.
    pub(crate) betas: AnthropicBetas,
}

impl<'a> Connection<'a> {
    /// The plaintext credential, or `None` when the attempt resolved none.
    fn key(&self) -> Option<&'a str> {
        self.credential.map(ProviderSecret::expose)
    }

    /// The attempt's credential as an `OpenAI`-protocol bearer for the
    /// supplier whose own endpoint is `public`.
    ///
    /// The credential is bound to `public` unless the connection configures
    /// another base, never to the client's `OpenAI` default. Returns `None`
    /// when the attempt has no credential.
    fn openai_auth(&self, public: &str) -> Option<OpenAiAuth> {
        let base = self.base.unwrap_or(public);
        Some(OpenAiAuth::new(self.key()?).with_base_url(base))
    }

    /// Pairs `auth` with the pooled transport composed at startup.
    ///
    /// This opens no connection and builds no network client or pool: the
    /// transport handle is shared. The pair lives for one attempt, so a rotated
    /// or revoked credential is never sent again.
    fn openai_client(&self, auth: OpenAiAuth) -> OpenAiClient {
        OpenAiClient::with_transport(auth, self.transport.clone(), self.retry.clone())
    }
}

impl Provider {
    /// Protocol this provider speaks for `operation`.
    ///
    /// Meaningful only for an operation [`ProviderAdapter::serves`] admits.
    pub(crate) const fn protocol(&self, operation: GatewayOperation) -> Wire {
        match self {
            Self::OpenAi(_) | Self::DeepSeek(_) | Self::Inactive => OpenAi::protocol(operation),
            Self::Anthropic(_) => Anthropic::PROTOCOL,
            Self::Gemini(_) => Gemini::protocol(operation),
            Self::Vertex(_) => Vertex::PROTOCOL,
            Self::Jev(_) => Jev::PROTOCOL,
            Self::Mistral(_) => Mistral::PROTOCOL,
            Self::Meta(_) => Meta::PROTOCOL,
            Self::Compatible(_) => Compatible::protocol(operation),
        }
    }

    /// Whether this provider refuses native bodies in `ingress` although its
    /// protocol can carry them.
    pub(crate) const fn refuses(&self, ingress: IngressDialect) -> bool {
        match self {
            Self::Gemini(_) => Gemini::refuses(ingress),
            Self::OpenAi(_)
            | Self::Anthropic(_)
            | Self::Vertex(_)
            | Self::Jev(_)
            | Self::DeepSeek(_)
            | Self::Mistral(_)
            | Self::Meta(_)
            | Self::Compatible(_)
            | Self::Inactive => false,
        }
    }

    /// Checks what only this provider cannot honor in a native
    /// `OpenAI`-protocol `body` of `operation`, and names the top-level member
    /// withheld from it, if any.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming the member this provider would
    /// ignore rather than honor.
    pub(crate) fn withheld(
        &self,
        operation: GatewayOperation,
        body: &RequestJson,
    ) -> Result<Option<&'static str>, UnsupportedRequest> {
        match self {
            Self::DeepSeek(_) => DeepSeek::withheld(operation, body).map(Some),
            Self::Mistral(_) => Mistral::withheld(body).map(Some),
            Self::Meta(_) => Meta::withheld(body).map(Some),
            Self::OpenAi(_)
            | Self::Anthropic(_)
            | Self::Gemini(_)
            | Self::Vertex(_)
            | Self::Jev(_)
            | Self::Compatible(_)
            | Self::Inactive => Ok(None),
        }
    }

    /// Provider id whose price catalog entries apply, or `None` when catalog
    /// prices never do.
    pub(crate) const fn catalog_id(&self) -> Option<&'static str> {
        match self {
            Self::OpenAi(_) => Some(OpenAi::CATALOG_ID),
            Self::Anthropic(_) => Some(Anthropic::CATALOG_ID),
            Self::Gemini(_) => Some(Gemini::CATALOG_ID),
            Self::Vertex(_) => Some(Vertex::CATALOG_ID),
            Self::Jev(_) => Jev::CATALOG_ID,
            Self::DeepSeek(_) => Some(DeepSeek::CATALOG_ID),
            Self::Mistral(_) => Some(Mistral::CATALOG_ID),
            Self::Meta(_) => Some(Meta::CATALOG_ID),
            Self::Compatible(_) => Compatible::CATALOG_ID,
            Self::Inactive => None,
        }
    }

    /// Whether an Agent's `prompt` provider may name this provider as its
    /// initial target.
    pub(crate) const fn answers_prompt(&self, prompt: &ProviderName) -> bool {
        match self {
            Self::OpenAi(_) => OpenAi::answers_prompt(prompt),
            Self::Anthropic(_) => Anthropic::answers_prompt(prompt),
            Self::Gemini(_) => Gemini::answers_prompt(prompt),
            Self::Vertex(_) => Vertex::answers_prompt(prompt),
            Self::Jev(_) => Jev::answers_prompt(prompt),
            Self::DeepSeek(_) => DeepSeek::answers_prompt(prompt),
            Self::Mistral(_) => Mistral::answers_prompt(prompt),
            Self::Meta(_) => Meta::answers_prompt(prompt),
            Self::Compatible(_) => Compatible::answers_prompt(prompt),
            Self::Inactive => false,
        }
    }

    /// Where this provider's requests go given the built-in `endpoints`, or
    /// `None` when its configured endpoint is unusable or it is
    /// [`Self::Inactive`].
    pub(crate) fn destination<'a>(
        &'a self,
        endpoints: &'a BuiltinEndpoints,
    ) -> Option<Destination<'a>> {
        Some(match self {
            Self::OpenAi(_) => endpoints.openai.as_ref().into(),
            Self::Anthropic(_) => endpoints.anthropic.as_ref().into(),
            Self::Gemini(_) => endpoints.gemini.as_ref().into(),
            Self::Vertex(_) => endpoints.vertex.as_ref().into(),
            Self::Jev(_) => endpoints.jev.as_ref().into(),
            Self::DeepSeek(_) => endpoints.deepseek.as_ref().into(),
            Self::Mistral(_) => endpoints.mistral.as_ref().into(),
            Self::Meta(_) => endpoints.meta.as_ref().into(),
            Self::Compatible(provider) => Destination::Configured(provider.endpoint()?),
            Self::Inactive => return None,
        })
    }
}

impl From<&ProviderDeployment> for Provider {
    /// Binds `deployment` to its supplier.
    ///
    /// Authentication the supplier does not accept still binds, so the tenant
    /// snapshot stays usable; building a client for it then fails.
    fn from(deployment: &ProviderDeployment) -> Self {
        let auth = &deployment.auth;
        match &deployment.adapter {
            ProviderAdapter::OpenAi => Self::OpenAi(OpenAi::new(auth)),
            ProviderAdapter::Anthropic => Self::Anthropic(Anthropic::new(auth)),
            ProviderAdapter::Gemini => Self::Gemini(Gemini::new(auth)),
            ProviderAdapter::Vertex { project, location } => {
                Self::Vertex(Vertex::new(project.clone(), location.clone(), auth))
            }
            ProviderAdapter::Jev => Self::Jev(Jev::new(auth)),
            ProviderAdapter::OpenAiCompatible { base_url } => {
                Self::Compatible(Compatible::new(base_url.as_str(), auth))
            }
            ProviderAdapter::DeepSeek => Self::DeepSeek(DeepSeek::new(auth)),
            ProviderAdapter::Mistral => Self::Mistral(Mistral::new(auth)),
            ProviderAdapter::Meta => Self::Meta(Meta::new(auth)),
            ProviderAdapter::Grok => Self::Inactive,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};
    use wyrd_spec::gateway::ProviderAuth;
    use wyrd_spec::ids::ModelId;

    use super::*;
    use crate::adapter::check;
    use crate::request::RequestJson;
    use crate::snapshot::PreparedDeployment;

    /// Requires `bind` to send a bearer credential to `expected` when no base
    /// URL is configured, with no other header.
    ///
    /// # Panics
    /// Panics when the credential is refused or its destination or headers
    /// differ.
    pub(crate) fn assert_public_destination(
        bind: impl Fn(&ProviderAuth, &Connection<'_>) -> Option<OpenAiAuth>,
        expected: &str,
    ) {
        let secret = ProviderSecret::new("sk-supplier".to_owned().into());
        let transport = HttpTransport::new(skald_providers::TransportConfig::default())
            .expect("transport builds");
        let credential = serde_json::from_value(json!({"bearer": {"credential": "key"}}));
        let connection = Connection {
            base: None,
            credential: Some(&secret),
            model: "m",
            transport: &transport,
            retry: &RetryPolicy::default(),
            betas: AnthropicBetas::default(),
        };
        let auth = bind(&credential.expect("auth decodes"), &connection)
            .expect("bearer authentication is accepted");
        assert_eq!(auth.base_url(), expected);
        let headers = auth.headers().expect("headers build");
        assert_eq!(headers.len(), 1, "only the supplier's own credential");
        assert_eq!(headers["authorization"], "Bearer sk-supplier");
    }

    /// Each provider builds a client only for the authentication it accepts,
    /// so a deployment stored with another style never sends its credential.
    #[test]
    fn providers_accept_only_their_own_authentication() {
        let bearer = json!({"bearer": {"credential": "key"}});
        let header = |name: &str| json!({"api_key_header": {"header": name, "credential": "key"}});
        let none = json!("none");
        let anthropic = header("x-api-key");
        let google = header("x-goog-api-key");
        let vertex = json!({"vertex": {"project": "acme", "location": "us-central1"}});
        let compatible = json!({"openai_compatible": {"base_url": "https://acme.example/v1"}});
        let styles = [&none, &bearer, &anthropic, &google];
        let secret = ProviderSecret::new("key".to_owned().into());
        let transport = HttpTransport::new(skald_providers::TransportConfig::default())
            .expect("transport builds");
        let retry = RetryPolicy::default();
        let connection = Connection {
            base: Some("https://provider.example"),
            credential: Some(&secret),
            model: "m",
            transport: &transport,
            retry: &retry,
            betas: AnthropicBetas::default(),
        };
        for (adapter, accepted) in [
            (json!("openai"), [false, true, false, false]),
            (json!("anthropic"), [false, false, true, false]),
            (json!("gemini"), [false, false, false, true]),
            (vertex, [false, true, false, false]),
            (json!("jev"), [false, true, false, false]),
            (compatible, [true, true, true, true]),
            (json!("deepseek"), [false, true, false, false]),
            (json!("grok"), [false; 4]),
            (json!("mistral"), [false, true, false, false]),
            (json!("meta"), [false, true, false, false]),
        ] {
            let built = styles.map(|auth: &Value| {
                let deployment: PreparedDeployment = serde_json::from_value(
                    json!({"name": "dep", "adapter": adapter, "auth": auth}),
                )
                .expect("deployment decodes");
                match deployment.provider() {
                    Provider::OpenAi(provider) => provider.client(&connection).is_some(),
                    Provider::Anthropic(provider) => provider.client(&connection).is_some(),
                    Provider::Gemini(provider) => provider.client(&connection).is_some(),
                    Provider::Vertex(provider) => provider.client(&connection).is_some(),
                    Provider::Jev(provider) => provider.client(&connection).is_some(),
                    Provider::DeepSeek(provider) => provider.client(&connection).is_some(),
                    Provider::Mistral(provider) => provider.client(&connection).is_some(),
                    Provider::Meta(provider) => provider.client(&connection).is_some(),
                    Provider::Compatible(provider) => provider.client(&connection).is_some(),
                    provider @ Provider::Inactive => {
                        provider.destination(&BuiltinEndpoints::default()).is_some()
                    }
                }
            });
            assert_eq!(built, accepted, "{adapter}");
        }
    }
    /// Vertex takes native `GenerateContent` bodies written for either Google
    /// provider, while Gemini refuses one written for Vertex.
    #[test]
    fn gemini_alone_refuses_a_native_vertex_body() {
        let vertex = json!({"vertex": {"project": "acme", "location": "us-central1"}});
        let body = RequestJson::from(json!({"contents": []}));
        let model = ModelId::new("gemini-2.5-pro").expect("model");
        for (adapter, ingress, accepted) in [
            (
                &json!("gemini"),
                IngressDialect::GeminiGenerateContent,
                true,
            ),
            (
                &json!("gemini"),
                IngressDialect::VertexGenerateContent,
                false,
            ),
            (&vertex, IngressDialect::GeminiGenerateContent, true),
            (&vertex, IngressDialect::VertexGenerateContent, true),
        ] {
            let deployment: PreparedDeployment =
                serde_json::from_value(json!({"name": "dep", "adapter": adapter, "auth": "none"}))
                    .expect("deployment decodes");
            let checked = check(
                ingress,
                GatewayOperation::ChatCompletions,
                false,
                &body,
                &deployment,
                &model,
                None,
            );
            assert_eq!(checked.is_ok(), accepted, "{adapter} {ingress:?}");
        }
    }
}
