//! Provider registry and runtime provider trait.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use async_trait::async_trait;
use skald_providers::{
    AnthropicClient, GoogleClient, JevClient, OpenAiClient, ProviderClient, ProviderError,
    ProviderStream, VertexClient,
    auth::{AnthropicAuth, JevAuth, OpenAiAuth},
};
use skald_spec::{
    ContextAccountingError, InputTokenCount, NativeCompactionResult, ProviderName, ProviderRequest,
    ProviderResponse,
};

use crate::mock::MockProvider;

static DEFAULT_REGISTRY: OnceLock<RwLock<Arc<ProviderRegistry>>> = OnceLock::new();

/// Runtime provider seam over the concrete Skald provider clients.
///
/// This trait is intentionally separate from [`ProviderClient`] (in
/// `skald-providers`) to keep `skald-runtime` decoupled from the concrete
/// client crate. The `provider_client_impl!` macro bridges them by delegation.
/// Any new method added to `ProviderClient` must be mirrored here manually.
#[async_trait]
pub trait Provider: Send + Sync + 'static {
    /// Sends one native provider request.
    ///
    /// # Errors
    /// Returns the [`ProviderError`] for a request variant the client does
    /// not serve, unusable credentials, a non-success answer, a failed
    /// exchange, or an undecodable answer.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError>;

    /// Sends one streaming native provider request.
    ///
    /// # Errors
    /// Returns the [`ProviderError`] for a request variant the client does
    /// not serve, unusable credentials, a non-success answer, a failed
    /// exchange, or an undecodable answer.
    async fn stream(&self, request: &ProviderRequest) -> Result<ProviderStream, ProviderError>;

    /// Returns the provider this client handles.
    fn name(&self) -> ProviderName;

    /// Calculates the input-token cost of one prepared outgoing request.
    ///
    /// Defaults to the local representation-aware conservative calculator in
    /// [`skald_providers::calculate_request_input_tokens`].
    ///
    /// # Errors
    /// Returns [`ProviderError::BadRequest`] when the request dialect or any of
    /// its media/content shapes cannot be accounted for with a hard bound, or a
    /// provider transport/status error if a remote counting endpoint is used.
    async fn count_input_tokens(
        &self,
        request: &ProviderRequest,
    ) -> Result<InputTokenCount, ProviderError> {
        skald_providers::calculate_request_input_tokens(request).map_err(
            |ContextAccountingError::Unsupported { dialect, reason }| {
                ProviderError::bad_request(dialect, reason)
            },
        )
    }

    /// Requests provider-native context compaction for one prepared request.
    ///
    /// Defaults to `Ok(None)` when the provider or route does not support
    /// native compaction.
    ///
    /// # Errors
    /// Returns [`ProviderError`] when a native compaction endpoint is called
    /// and fails with auth, transport, HTTP status, timeout, or decode errors.
    async fn compact(
        &self,
        _request: &ProviderRequest,
    ) -> Result<Option<NativeCompactionResult>, ProviderError> {
        Ok(None)
    }
}

macro_rules! provider_client_impl {
    ($client:ty, $name:expr) => {
        #[async_trait]
        impl Provider for $client {
            async fn send(
                &self,
                request: &ProviderRequest,
            ) -> Result<ProviderResponse, ProviderError> {
                ProviderClient::send(self, request).await
            }

            async fn stream(
                &self,
                request: &ProviderRequest,
            ) -> Result<ProviderStream, ProviderError> {
                ProviderClient::stream(self, request).await
            }

            fn name(&self) -> ProviderName {
                $name
            }

            async fn count_input_tokens(
                &self,
                request: &ProviderRequest,
            ) -> Result<InputTokenCount, ProviderError> {
                ProviderClient::count_input_tokens(self, request).await
            }

            async fn compact(
                &self,
                request: &ProviderRequest,
            ) -> Result<Option<NativeCompactionResult>, ProviderError> {
                ProviderClient::compact(self, request).await
            }
        }
    };
}

provider_client_impl!(OpenAiClient, ProviderName::OpenAi);
provider_client_impl!(AnthropicClient, ProviderName::Anthropic);
provider_client_impl!(GoogleClient, ProviderName::Google);
provider_client_impl!(VertexClient, ProviderName::Vertex);
provider_client_impl!(JevClient, ProviderName::Jev);

/// Immutable provider registry keyed by native provider name.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    inner: HashMap<ProviderName, Arc<dyn Provider>>,
}

impl ProviderRegistry {
    /// Creates an empty provider registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a registry from environment-backed built-in clients.
    ///
    /// Missing provider environment variables skip that provider; callers can
    /// still register explicit clients or mocks afterwards.
    pub fn from_env(default_google_model: impl AsRef<str>) -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(MockProvider::echo()));
        if let Ok(client) = OpenAiClient::from_env() {
            registry.register(Arc::new(client));
        }
        if let Ok(client) = AnthropicClient::from_env() {
            registry.register(Arc::new(client));
        }
        if let Ok(client) = GoogleClient::from_env(default_google_model.as_ref()) {
            registry.register(Arc::new(client));
        }
        if let Ok(client) = VertexClient::from_env(default_google_model.as_ref()) {
            registry.register(Arc::new(client));
        }
        if let Ok(client) = JevClient::from_env() {
            registry.register(Arc::new(client));
        }
        registry
    }

    /// Registers or replaces one provider client.
    pub fn register(&mut self, client: Arc<dyn Provider>) {
        self.inner.insert(client.name(), client);
    }

    /// Returns the registered provider client for `name`.
    pub fn get(&self, name: &ProviderName) -> Option<Arc<dyn Provider>> {
        self.inner.get(name).map(Arc::clone)
    }

    /// Returns the registered provider names.
    pub fn names(&self) -> impl Iterator<Item = &ProviderName> {
        self.inner.keys()
    }

    /// Returns the number of registered providers.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true when no providers are registered.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Fluent builder: register one provider and return `self`.
    #[must_use]
    pub fn with(mut self, client: Arc<dyn Provider>) -> Self {
        self.register(client);
        self
    }

    /// Build a single-provider registry for `name` pointed at `base_url`.
    ///
    /// For OpenAI and Anthropic the API key falls back to the relevant
    /// environment variable when `api_key` is `None`. Google and Vertex
    /// require an OpenAI-compatible gateway (use `ProviderName::OpenAi`).
    ///
    /// # Errors
    ///
    /// Returns `ProviderError` when the API key is missing from both the
    /// argument and the environment, or when client construction fails.
    pub fn for_provider(
        name: &skald_spec::ProviderName,
        base_url: impl Into<String>,
        api_key: Option<impl Into<String>>,
    ) -> Result<Self, ProviderError> {
        let base_url = base_url.into();
        let api_key = api_key.map(Into::into);
        match name {
            skald_spec::ProviderName::OpenAi => {
                let auth = match api_key {
                    Some(key) => OpenAiAuth::new(key).with_base_url(base_url),
                    None => OpenAiAuth::from_env()?.with_base_url(base_url),
                };
                Ok(Self::new().with(Arc::new(OpenAiClient::new(auth)?)))
            }
            skald_spec::ProviderName::Anthropic => {
                let auth = match api_key {
                    Some(key) => AnthropicAuth::new(key).with_base_url(base_url),
                    None => AnthropicAuth::from_env()?.with_base_url(base_url),
                };
                Ok(Self::new().with(Arc::new(AnthropicClient::new(auth)?)))
            }
            skald_spec::ProviderName::Jev => {
                let auth = match api_key {
                    Some(key) => JevAuth::new(key).with_base_url(base_url),
                    None => JevAuth::from_env()?.with_base_url(base_url),
                };
                Ok(Self::new().with(Arc::new(JevClient::new(auth)?)))
            }
            skald_spec::ProviderName::Google | skald_spec::ProviderName::Vertex => {
                Err(ProviderError::auth(
                    "google",
                    "route Google and Vertex models through an OpenAI-compatible gateway \
                     (use ProviderName::OpenAi with provider_base_url pointing at the gateway)",
                ))
            }
            skald_spec::ProviderName::Custom(name) => Err(ProviderError::auth(
                name,
                "custom providers do not support provider_base_url overrides",
            )),
        }
    }
}

/// Return the process default provider registry.
pub fn default_registry() -> Arc<ProviderRegistry> {
    let lock = DEFAULT_REGISTRY
        .get_or_init(|| RwLock::new(Arc::new(ProviderRegistry::from_env("gemini-2.5-flash"))));
    match lock.read() {
        Ok(registry) => registry.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Refresh the process default provider registry from environment-backed clients.
pub fn refresh_default_registry_from_env() -> Arc<ProviderRegistry> {
    let registry = Arc::new(ProviderRegistry::from_env("gemini-2.5-flash"));
    let lock = DEFAULT_REGISTRY.get_or_init(|| RwLock::new(registry.clone()));
    match lock.write() {
        Ok(mut current) => {
            *current = registry.clone();
        }
        Err(poisoned) => {
            *poisoned.into_inner() = registry.clone();
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;
    use skald_providers::{ProviderError, ProviderStream, calculate_request_input_tokens};
    use skald_spec::{ProviderName, ProviderRequest, ProviderResponse};

    use super::{Provider, ProviderRegistry};

    /// Provider that overrides nothing, so counting uses the trait default.
    struct DefaultCounting;

    #[async_trait]
    impl Provider for DefaultCounting {
        /// Refuses every send; counting never sends.
        ///
        /// # Errors
        /// Always returns [`ProviderError`] because this test provider never
        /// executes send requests.
        async fn send(&self, _: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
            Err(ProviderError::bad_request("test", "send unused"))
        }

        /// Refuses every stream; counting never streams.
        ///
        /// # Errors
        /// Always returns [`ProviderError`] because this test provider never
        /// executes stream requests.
        async fn stream(&self, _: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
            Err(ProviderError::bad_request("test", "stream unused"))
        }

        /// Names a custom provider.
        fn name(&self) -> ProviderName {
            ProviderName::Custom("default-counting".to_owned())
        }
    }

    /// The runtime trait default and a registered native client both answer
    /// with the shared provider estimator and refuse what it cannot bound.
    #[tokio::test]
    async fn default_and_native_counting_use_the_provider_estimator() {
        let native = ProviderRegistry::for_provider(
            &ProviderName::OpenAi,
            "http://localhost",
            Some("sk-test"),
        )
        .expect("OpenAI registry builds")
        .get(&ProviderName::OpenAi)
        .expect("OpenAI client is registered");
        let supported = ProviderRequest::OpenAiChatCompletion(
            serde_json::from_value(json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Inspect run A"}]
            }))
            .expect("chat request decodes"),
        );
        let raw = ProviderRequest::RawV1 {
            provider: ProviderName::OpenAi,
            body: json!({"prompt": "hi"}),
        };
        let expected = calculate_request_input_tokens(&supported).expect("chat request accounts");

        for provider in [&DefaultCounting as &dyn Provider, native.as_ref()] {
            assert_eq!(
                provider
                    .count_input_tokens(&supported)
                    .await
                    .expect("supported request counts"),
                expected
            );
            assert!(matches!(
                provider.count_input_tokens(&raw).await,
                Err(ProviderError::BadRequest { .. })
            ));
        }
    }
}
