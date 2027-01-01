//! Gateway provider endpoints of the test server.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use url::Url;
use wyrd_gateway::BuiltinEndpoints;

use super::WyrdTestServerBuilder;

impl WyrdTestServerBuilder {
    /// Dispatch gateway calls over HTTP with built-in adapters at `endpoints`.
    ///
    /// Default off: an ordinary test server's gateway admits and accounts calls
    /// but reaches no provider. Journeys that prove public ingress against
    /// local mock upstreams opt in here. The engine is the production
    /// composition, with the non-production endpoint policy so loopback mocks
    /// are reachable and the fixed operator credential bindings as its only
    /// credential sources.
    #[must_use]
    pub fn with_gateway_endpoints_for_test(mut self, endpoints: BuiltinEndpoints) -> Self {
        self.gateway_endpoints = Some(Box::new(endpoints));
        self
    }

    /// Dispatch gateway calls over HTTP with every built-in adapter rooted at
    /// one local mock upstream `root`.
    ///
    /// `OpenAI`, Grok, Mistral and Meta are served under `root`'s `/v1` segment;
    /// Anthropic, Gemini, Vertex, Jev, and `DeepSeek` at `root` itself, where
    /// each provider's native paths begin.
    /// Delegates to [`Self::with_gateway_endpoints_for_test`]. Verifier judges
    /// call the gateway too, so a language journey roots every model path at
    /// one local mock.
    #[must_use]
    pub fn with_gateway_provider_root_for_test(self, root: Url) -> Self {
        let mut versioned = root.clone();
        versioned.set_path("/v1");
        self.with_gateway_endpoints_for_test(BuiltinEndpoints {
            openai: Some(versioned.clone()),
            anthropic: Some(root.clone()),
            gemini: Some(root.clone()),
            vertex: Some(root.clone()),
            jev: Some(root.clone()),
            deepseek: Some(root),
            grok: Some(versioned.clone()),
            mistral: Some(versioned.clone()),
            meta: Some(versioned),
        })
    }

    /// Dispatch gateway calls over HTTP with every built-in adapter targeting
    /// its real provider endpoint.
    ///
    /// Only the opt-in live provider smoke lane asks for this: an ordinary
    /// journey roots the adapters at a local mock with
    /// [`Self::with_gateway_provider_root_for_test`] and never reaches a real
    /// provider. Delegates to [`Self::with_gateway_endpoints_for_test`] with
    /// no overrides, so each adapter keeps its production base URL.
    #[must_use]
    pub fn with_live_gateway_providers_for_test(mut self) -> Self {
        if self.gateway_price_catalog.is_none() {
            self.gateway_price_catalog = Some(Box::new(
                wyrd_server_gateway::GatewayPriceCatalogConfig::default(),
            ));
        }
        self.with_gateway_endpoints_for_test(BuiltinEndpoints::default())
    }
}
