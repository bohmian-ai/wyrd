//! Google Vertex AI: bearer authentication, project and location paths, and
//! the `GenerateContent` protocol it shares with Gemini.

use skald_providers::VertexClient;
use skald_providers::auth::{GoogleOAuth, VertexAuth};
use skald_spec::ProviderName;
use wyrd_spec::gateway::{ProviderAuth, VertexLocation};

use super::Connection;
use crate::protocols::Wire;

/// A deployment served by Vertex AI.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Vertex {
    /// Google Cloud project in every request path.
    project: VertexLocation,
    /// Google Cloud location in every request path, which also selects the
    /// public regional endpoint.
    location: VertexLocation,
    /// Whether the deployment authenticates with a bearer access token, the
    /// only style Vertex accepts.
    accepted: bool,
}

impl Vertex {
    /// Catalog provider id of Google models, shared with Gemini.
    pub(super) const CATALOG_ID: &'static str = "google";

    /// Every served operation speaks `GenerateContent`.
    pub(super) const PROTOCOL: Wire = Wire::Google;

    /// Binds a deployment of `project` in `location` authenticating with
    /// `auth`.
    pub(super) fn new(
        project: VertexLocation,
        location: VertexLocation,
        auth: &ProviderAuth,
    ) -> Self {
        Self {
            project,
            location,
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// Whether `vertex` Prompts may target Vertex.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        matches!(prompt, ProviderName::Vertex)
    }

    /// Authenticates a Vertex client for one attempt over `connection`.
    ///
    /// Returns `None` when the deployment's authentication is not a bearer
    /// token, the attempt has no credential, or another Rustls crypto provider
    /// already owns the process, which [`GoogleOAuth::from_access_token`]
    /// refuses. The token itself is accepted as issued, not checked here.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<VertexClient> {
        if !self.accepted {
            return None;
        }
        let oauth = GoogleOAuth::from_access_token(connection.key()?).ok()?;
        let auth = VertexAuth::new(self.project.as_str(), self.location.as_str(), oauth);
        let auth = match connection.base {
            Some(base) => auth.with_base_url(base),
            None => auth,
        };
        Some(VertexClient::with_transport(
            auth,
            connection.model,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
