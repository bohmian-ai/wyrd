//! Validated GitHub App settings shared by [`crate::GithubApp`] and server boot.

use std::fmt::{Debug, Formatter};

use secrecy::SecretString;
use url::Url;

/// A complete, validated GitHub App configuration.
#[derive(Clone)]
pub struct GithubAppSettings {
    /// GitHub App id.
    pub app_id: u64,
    /// GitHub App slug.
    pub slug: String,
    /// GitHub web origin, without a trailing slash.
    pub web_origin: Url,
    /// GitHub REST API base, without a trailing slash.
    pub api_origin: Url,
    /// This deployment's public base URL, without a trailing slash.
    pub public_url: Url,
    /// OAuth client id.
    pub oauth_client_id: String,
    /// OAuth client secret.
    pub oauth_client_secret: SecretString,
    /// The App JWT's RS256 signing key, proven to sign at validation.
    pub signing_key: jsonwebtoken::EncodingKey,
    /// Webhook HMAC secret.
    pub webhook_secret: SecretString,
}

impl Debug for GithubAppSettings {
    /// Redacting debug: prints the App identity and origins, never a secret.
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubAppSettings")
            .field("app_id", &self.app_id)
            .field("slug", &self.slug)
            .field("web_origin", &self.web_origin.as_str())
            .field("api_origin", &self.api_origin.as_str())
            .field("public_url", &self.public_url.as_str())
            .finish_non_exhaustive()
    }
}

impl GithubAppSettings {
    /// The configured GitHub host: the web origin's host, with its port when
    /// not the scheme default. Installation association is scoped to it.
    #[must_use]
    pub fn host(&self) -> String {
        let host = self.web_origin.host_str().unwrap_or_default();
        match self.web_origin.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }
}
