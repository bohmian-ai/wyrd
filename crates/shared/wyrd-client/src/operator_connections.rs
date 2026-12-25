//! Operator connection management: the tenant's encrypted provider credentials.
//!
//! The shared implementation every first-class SDK, the CLI, and MCP project.
//! It owns no durable state: the server validates, encrypts, authorizes, and
//! audits each request. Secrets travel only inside write-only
//! [`SecretBearer`] request fields, and every response is the redacted
//! [`OperatorConnectionView`].

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;

use reqwest::Method;

use crate::client::WyrdClient;

// The wire contract this handle speaks, re-exported so an SDK user reaches one
// module for the capability and its types.
pub use wyrd_spec::auth::SecretBearer;
pub use wyrd_spec::error::WyrdError;
pub use wyrd_spec::ids::{ConnectionName, OperatorConnectionId};
use wyrd_spec::operator_connection::OperatorConnectionPage;
pub use wyrd_spec::operator_connection::{
    CreateOperatorConnectionRequest, HttpAuthScheme, HttpConnectionAuth, HttpsOrigin,
    OperatorConnectionConfig, OperatorConnectionStatus, OperatorConnectionView, OperatorProvider,
    UpdateOperatorConnectionRequest,
};

/// Cheap-to-clone, tenant-scoped Operator connection handle.
///
/// Shaped like [`Principals`](crate::Principals): one `Arc`-shared
/// authenticated client and discoverable inherent methods.
#[derive(Clone)]
pub struct OperatorConnections {
    /// Shared authenticated client owning transport, credentials, and the
    /// access-token cache.
    client: Arc<WyrdClient>,
}

impl Debug for OperatorConnections {
    /// Prints the handle without its client, which holds credential material.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("OperatorConnections")
            .finish_non_exhaustive()
    }
}

impl OperatorConnections {
    /// Connect the handle through the ambient client, as
    /// [`WyrdClient::from_global`] resolves it.
    ///
    /// Completes any credential exchange the resolved credential requires
    /// before returning; a presented-as-is bearer or fresh cached token is
    /// reused without a request.
    ///
    /// # Errors
    /// Returns a Wyrd error when the global config file cannot be read or
    /// parsed, no credential can be resolved, or a required exchange is
    /// refused or unreachable.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(WyrdClient::connect_ambient().await?),
        })
    }

    /// Connect the handle as `client`'s principal, used as given.
    ///
    /// # Arguments
    /// * `client` - The client every request is sent through, such as a
    ///   delegated client from [`WyrdClient::on_behalf_of`].
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(client.connected().await?),
        })
    }

    /// Create one connection and return its redacted view.
    ///
    /// # Arguments
    /// * `request` - The provider-tagged connection: its name, configuration, and
    ///   secret.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:write`, the body
    /// is invalid, the name is taken for the provider, the server's active key
    /// is unavailable, or the request fails.
    pub async fn create(
        &self,
        request: &CreateOperatorConnectionRequest,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, "/v1/operator-connections", Some(request))
            .await
    }

    /// List every connection of the tenant, redacted, in provider then name
    /// order.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:read` or the
    /// request fails.
    pub async fn list(&self) -> Result<Vec<OperatorConnectionView>, WyrdError> {
        let page: OperatorConnectionPage = self
            .client
            .http
            .request_json::<(), _>(Method::GET, "/v1/operator-connections", None)
            .await?;
        Ok(page.connections)
    }

    /// Read one connection, redacted.
    ///
    /// # Arguments
    /// * `connection_id` - The connection to read.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:read`, the
    /// connection is not in the caller's tenant, or the request fails.
    pub async fn get(
        &self,
        connection_id: &OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::GET, &Self::path(connection_id), None)
            .await
    }

    /// Patch one connection: omitted fields are preserved, a supplied secret
    /// replaces the stored one, and `status` disables or re-enables it.
    ///
    /// # Arguments
    /// * `connection_id` - The connection to patch.
    /// * `request` - The provider-tagged changes; its provider must match the
    ///   stored one, and omitted fields keep their stored values.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:write`, the
    /// connection is unknown, the provider tag differs, the update is invalid,
    /// the active key is unavailable, or the request fails.
    pub async fn update(
        &self,
        connection_id: &OperatorConnectionId,
        request: &UpdateOperatorConnectionRequest,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.client
            .http
            .request_json(Method::PATCH, &Self::path(connection_id), Some(request))
            .await
    }

    /// Disable one connection; it is never deleted.
    ///
    /// # Arguments
    /// * `connection_id` - The connection to disable.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:write`, the
    /// connection is unknown, or the request fails.
    pub async fn disable(
        &self,
        connection_id: &OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::DELETE, &Self::path(connection_id), None)
            .await
    }

    /// Renew one connection's encryption: the server reseals its unchanged
    /// secret under a fresh data key and keeps its identity, status, and
    /// secret version. A disabled connection stays disabled.
    ///
    /// This does not replace or revoke the credential at its provider; use
    /// [`Self::update`] with a new secret for a leaked or expired one.
    ///
    /// Renewal ships through HTTP and the CLI only, so it is gated on
    /// `internal`, which no first-class SDK enables.
    ///
    /// # Arguments
    /// * `connection_id` - The connection whose secret is resealed.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks `connections:write`, the
    /// connection is unknown, a concurrent write changed it first, the stored
    /// secret cannot be opened or resealed, or the request fails.
    #[cfg(feature = "internal")]
    pub async fn renew_encryption(
        &self,
        connection_id: &OperatorConnectionId,
    ) -> Result<OperatorConnectionView, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(
                Method::POST,
                &format!("{}/renew-encryption", Self::path(connection_id)),
                None,
            )
            .await
    }

    /// The item route for `connection_id`.
    fn path(connection_id: &OperatorConnectionId) -> String {
        format!("/v1/operator-connections/{connection_id}")
    }
}
