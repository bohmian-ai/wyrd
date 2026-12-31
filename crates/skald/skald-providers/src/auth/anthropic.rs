//! Anthropic API-key authentication.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::fmt;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::error::{ProviderError, ProviderResult};

/// Anthropic auth material and endpoint configuration.
#[derive(Clone)]
pub struct AnthropicAuth {
    api_key: SecretString,
    version: String,
    betas: Option<String>,
    base_url: String,
}

impl AnthropicAuth {
    /// Messages API version sent unless the environment overrides it.
    pub const VERSION: &'static str = "2023-06-01";

    /// Creates Anthropic auth from an API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: super::secret(api_key),
            version: Self::VERSION.to_owned(),
            betas: None,
            base_url: "https://api.anthropic.com".to_owned(),
        }
    }

    /// Loads Anthropic auth from environment variables.
    pub fn from_env() -> ProviderResult<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| ProviderError::auth("anthropic", "ANTHROPIC_API_KEY is not set"))?;
        let mut auth = Self::new(api_key);
        if let Ok(version) = std::env::var("ANTHROPIC_VERSION") {
            auth.version = version;
        }
        auth.betas = std::env::var("ANTHROPIC_BETA").ok();
        if let Ok(base_url) = std::env::var("ANTHROPIC_BASE_URL") {
            let parsed = Url::parse(&base_url).map_err(|_| {
                ProviderError::auth("anthropic", "ANTHROPIC_BASE_URL is not a valid URL")
            })?;
            if parsed.scheme() != "https" {
                return Err(ProviderError::auth(
                    "anthropic",
                    "ANTHROPIC_BASE_URL must use https scheme",
                ));
            }
            auth.base_url = base_url;
        }
        Ok(auth)
    }

    /// Overrides the base API URL, primarily for local tests.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Sets the optional beta header value.
    #[must_use]
    pub fn with_betas(mut self, betas: impl Into<String>) -> Self {
        self.betas = Some(betas.into());
        self
    }

    /// Returns the configured base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Builds Anthropic request headers with secrets redacted from errors.
    ///
    /// The API key header is marked sensitive so it never appears in debug
    /// output.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Decode`] when the key, version, or beta value is
    /// not a valid header value.
    pub fn headers(&self) -> ProviderResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        let mut key = HeaderValue::from_str(self.api_key.expose_secret())
            .map_err(|error| ProviderError::decode("anthropic", error))?;
        key.set_sensitive(true);
        headers.insert(HeaderName::from_static("x-api-key"), key);
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_str(&self.version)
                .map_err(|error| ProviderError::decode("anthropic", error))?,
        );
        if let Some(betas) = &self.betas {
            headers.insert(
                HeaderName::from_static("anthropic-beta"),
                HeaderValue::from_str(betas)
                    .map_err(|error| ProviderError::decode("anthropic", error))?,
            );
        }
        Ok(headers)
    }
}

impl fmt::Debug for AnthropicAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnthropicAuth")
            .field("api_key", &"<redacted>")
            .field("version", &self.version)
            .field("betas", &self.betas)
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The version and betas travel as their own headers beside the sensitive
    /// key, and no beta header is sent when none is set.
    #[test]
    fn headers_carry_version_and_configured_betas() {
        let auth = AnthropicAuth::new("sk-ant");
        let headers = auth.headers().expect("headers build");
        assert_eq!(headers["anthropic-version"], AnthropicAuth::VERSION);
        assert!(!headers.contains_key("anthropic-beta"));

        let headers = auth
            .with_betas("effort-2025-11-24,claude-code-20250219")
            .headers()
            .expect("headers build");
        assert_eq!(
            headers["anthropic-beta"],
            "effort-2025-11-24,claude-code-20250219"
        );
        assert!(headers["x-api-key"].is_sensitive());
        assert_eq!(headers.len(), 3);
    }
}
