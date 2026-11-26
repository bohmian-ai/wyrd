//! Browser real-user-monitoring client.
//!
//! [`Rum`] projects the `/v1/rum/applications` routes onto typed `wyrd-spec`
//! contracts: application registration, batch ingest, private source-map
//! artifacts, and the session, error, and performance reads. The server owns
//! authorization, deduplication, storage, and source-map resolution; this
//! handle only chooses the route, encodes the input, and decodes the response.

use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;
use wyrd_spec::error::WyrdError;

/// RUM contracts, so SDK callers build every input and decode every response
/// without depending on `wyrd-spec` directly.
pub use wyrd_spec::ids::{RumApplicationName, RumSourceArtifactId};
pub use wyrd_spec::rum::*;

use crate::WyrdClient;

/// Route prefix for applications.
const APPLICATIONS: &str = "/v1/rum/applications";

/// RUM handle over one shared [`WyrdClient`].
///
/// Cloning is cheap; the underlying client shares its connection pool and
/// token cache.
#[derive(Debug, Clone)]
pub struct Rum {
    /// Authenticated transport used for every RUM request.
    client: WyrdClient,
}

impl Rum {
    /// Connect the handle through the ambient client, as
    /// [`WyrdClient::from_global`] resolves it.
    ///
    /// # Errors
    /// Returns the configuration or credential-resolution error, or the
    /// server's stable error when a required exchange is refused.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            client: WyrdClient::connect_ambient().await?,
        })
    }

    /// Connect the handle as `client`'s principal.
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            client: client.connected().await?,
        })
    }

    /// Creates or replaces application `name`, keeping its identity on
    /// replacement.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn put_application(
        &self,
        name: &RumApplicationName,
        application: &RumApplicationWrite,
    ) -> Result<RumApplication, WyrdError> {
        self.send(Method::PUT, &application_path(name), Some(application))
            .await
    }

    /// Reads application `name`.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn application(
        &self,
        name: &RumApplicationName,
    ) -> Result<RumApplication, WyrdError> {
        self.send(Method::GET, &application_path(name), None::<&()>)
            .await
    }

    /// Lists one page of the applications whose Service the caller may
    /// read, by name; pass the answer's `next_after` as `page.after` for the
    /// next page.
    ///
    /// # Errors
    /// Returns an internal error when `page` cannot be encoded, or the
    /// server's invalid-request, permission, or availability error.
    pub async fn applications(
        &self,
        page: &RumApplicationPage,
    ) -> Result<RumApplicationList, WyrdError> {
        let path = format!("{APPLICATIONS}?{}", encode(page)?);
        self.send(Method::GET, &path, None::<&()>).await
    }

    /// Deletes application `name` with its source artifacts.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn delete_application(&self, name: &RumApplicationName) -> Result<(), WyrdError> {
        self.client
            .http
            .request_raw(Method::DELETE, &application_path(name))
            .await
            .map(drop)
    }

    /// Submits one event batch; a retried batch is accepted again without
    /// storing its events twice.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn ingest(
        &self,
        name: &RumApplicationName,
        batch: &RumBatch,
    ) -> Result<RumBatchReceipt, WyrdError> {
        let path = format!("{}/batches", application_path(name));
        self.send(Method::POST, &path, Some(batch)).await
    }

    /// Uploads one private source map for `identity`, replacing the live map
    /// with the same identity.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn upload_source(
        &self,
        name: &RumApplicationName,
        identity: &RumSourceArtifactIdentity,
        source_map: Vec<u8>,
    ) -> Result<RumSourceArtifact, WyrdError> {
        let path = format!("{}/sources?{}", application_path(name), encode(identity)?);
        let response = self
            .client
            .http
            .request_stream(Method::POST, &path, source_map.into())
            .await?;
        response.json().await.map_err(|error| WyrdError::Internal {
            message: format!("undecodable source artifact: {error}"),
            details: serde_json::json!({"transport": "http"}),
        })
    }

    /// Lists application `name`'s live source artifacts, newest first.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn sources(
        &self,
        name: &RumApplicationName,
    ) -> Result<RumSourceArtifactList, WyrdError> {
        let path = format!("{}/sources", application_path(name));
        self.send(Method::GET, &path, None::<&()>).await
    }

    /// Deletes one source artifact and its stored bytes.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn delete_source(
        &self,
        name: &RumApplicationName,
        artifact: RumSourceArtifactId,
    ) -> Result<(), WyrdError> {
        let path = format!("{}/sources/{artifact}", application_path(name));
        self.client
            .http
            .request_raw(Method::DELETE, &path)
            .await
            .map(drop)
    }

    /// Lists sessions active in `range`, most recent first.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn sessions(
        &self,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumSessionList, WyrdError> {
        self.read(name, "sessions", range).await
    }

    /// Reads session `session`'s events in `range`, in sequence order.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn session(
        &self,
        name: &RumApplicationName,
        session: Uuid,
        range: &RumRange,
    ) -> Result<RumSessionTimeline, WyrdError> {
        self.read(name, &format!("sessions/{session}"), range).await
    }

    /// Lists errors in `range` grouped by type and message.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn errors(
        &self,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumErrorGroupList, WyrdError> {
        self.read(name, "errors", range).await
    }

    /// Reads one error event with its source-mapped stack.
    ///
    /// # Errors
    /// Returns the server's permission, not-found, or availability error.
    pub async fn error(
        &self,
        name: &RumApplicationName,
        event: Uuid,
        range: &RumRange,
    ) -> Result<RumErrorDetail, WyrdError> {
        self.read(name, &format!("errors/{event}"), range).await
    }

    /// Reads vital and resource performance in `range`.
    ///
    /// # Errors
    /// Returns the server's permission, invalid-request, or availability error.
    pub async fn performance(
        &self,
        name: &RumApplicationName,
        range: &RumRange,
    ) -> Result<RumPerformance, WyrdError> {
        self.read(name, "performance", range).await
    }

    /// GETs `rest` under application `name` with `range` as the query.
    ///
    /// # Errors
    /// Returns an internal error when `range` cannot be encoded, or the
    /// transport and server errors of [`Self::send`].
    async fn read<D: DeserializeOwned>(
        &self,
        name: &RumApplicationName,
        rest: &str,
        range: &RumRange,
    ) -> Result<D, WyrdError> {
        let path = format!("{}/{rest}?{}", application_path(name), encode(range)?);
        self.send(Method::GET, &path, None::<&()>).await
    }

    /// Sends one JSON request through the shared transport.
    ///
    /// # Errors
    /// Returns the transport error, or the server's problem as a
    /// [`WyrdError`] for a refused request.
    async fn send<S: Serialize, D: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&S>,
    ) -> Result<D, WyrdError> {
        self.client.http.request_json(method, path, body).await
    }
}

/// Route for one application; names are grammar-validated and URL-safe.
fn application_path(name: &RumApplicationName) -> String {
    format!("{APPLICATIONS}/{}", name.as_str())
}

/// URL-encodes `query`.
///
/// # Errors
/// Returns an internal error when `query` has no URL-encoded form.
fn encode<Q: Serialize>(query: &Q) -> Result<String, WyrdError> {
    serde_urlencoded::to_string(query).map_err(|error| WyrdError::Internal {
        message: format!("unencodable RUM query: {error}"),
        details: serde_json::json!({}),
    })
}
