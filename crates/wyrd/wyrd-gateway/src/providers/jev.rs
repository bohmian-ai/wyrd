//! TypeSafe Jev: bearer authentication and the `systemone` protocol.

use skald_providers::JevClient;
use skald_providers::auth::JevAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::ProviderAuth;

use super::Connection;
use crate::protocols::Wire;

/// A deployment served by Jev.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Jev {
    /// Whether the deployment uses bearer authentication, the only style
    /// Jev accepts.
    accepted: bool,
}

impl Jev {
    /// The price catalog has no Jev entries.
    pub(super) const CATALOG_ID: Option<&'static str> = None;

    /// Every served operation speaks `systemone`.
    pub(super) const PROTOCOL: Wire = Wire::Jev;

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// Whether `jev` Prompts may target Jev.
    pub(super) const fn answers_prompt(prompt: &ProviderName) -> bool {
        matches!(prompt, ProviderName::Jev)
    }

    /// Authenticates a Jev client for one attempt over `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<JevClient> {
        if !self.accepted {
            return None;
        }
        let auth = JevAuth::new(connection.key()?);
        let auth = match connection.base {
            Some(base) => auth.with_base_url(base),
            None => auth,
        };
        Some(JevClient::with_transport(
            auth,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }
}
