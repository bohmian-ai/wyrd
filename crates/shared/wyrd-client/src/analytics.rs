//! Saved analytics: tenant-owned queries, charts and dashboards.
//!
//! The shared implementation every first-class SDK, the CLI, and MCP project.
//! It owns no durable state: the server validates, versions, authorizes,
//! audits, and executes each request as the caller.

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;

use reqwest::Method;

use crate::client::WyrdClient;

// The wire contract this handle speaks, re-exported so an SDK user reaches one
// module for the capability and its types.
pub use wyrd_spec::analytics::*;
pub use wyrd_spec::auth::{BindingSubject, PrincipalId, PrincipalKindTag};
pub use wyrd_spec::error::WyrdError;
pub use wyrd_spec::ids::{AnalyticsAssetId, CardName, CardUid, RoleBindingId};
pub use wyrd_spec::vala::api::QueryParam;

/// Cheap-to-clone, tenant-scoped saved analytics handle.
///
/// Shaped like [`Principals`](crate::Principals): one `Arc`-shared
/// authenticated client and discoverable inherent methods.
#[derive(Clone)]
pub struct Analytics {
    /// Shared authenticated client owning transport, credentials, and the
    /// access-token cache.
    client: Arc<WyrdClient>,
}

impl Debug for Analytics {
    /// Prints the handle without its client, which holds credential material.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Analytics").finish_non_exhaustive()
    }
}

impl Analytics {
    /// Connect the handle through the ambient client, as
    /// [`WyrdClient::from_global`] resolves it.
    ///
    /// # Errors
    /// Returns a Wyrd error when no credential can be resolved or a required
    /// exchange is refused or unreachable.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(WyrdClient::connect_ambient().await?),
        })
    }

    /// Connect the handle as `client`'s principal, used as given.
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(client.connected().await?),
        })
    }

    /// The path of one asset, followed by `suffix`.
    fn path(id: &AnalyticsAssetId, suffix: &str) -> String {
        format!("/v1/analytics/assets/{id}{suffix}")
    }

    /// List the assets the caller may read.
    ///
    /// # Errors
    /// Returns a Wyrd error when the filter is invalid or the request fails.
    ///
    /// # Panics
    /// Never in practice: a filter of optional scalar fields always
    /// URL-encodes.
    pub async fn list(
        &self,
        query: &ListAnalyticsAssetsQuery,
    ) -> Result<AnalyticsAssetList, WyrdError> {
        let query = serde_urlencoded::to_string(query)
            .expect("an analytics filter of optional scalars always URL-encodes");
        self.client
            .http
            .request_json::<(), _>(Method::GET, &format!("/v1/analytics/assets?{query}"), None)
            .await
    }

    /// Save one new query, chart or dashboard at revision 1.
    ///
    /// # Errors
    /// Returns a Wyrd error when the definition is invalid, an association needs that family's Card write, a reference is archived or private, the caller lacks query access, or the request fails.
    pub async fn create(
        &self,
        request: &CreateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, "/v1/analytics/assets", Some(request))
            .await
    }

    /// Read one asset at its current revision.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset does not exist or the caller cannot read it (`WYRD_ANALYTICS_404_ASSET_NOT_FOUND`), or the request fails.
    pub async fn get(&self, id: &AnalyticsAssetId) -> Result<AnalyticsAsset, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::GET, &Self::path(id, ""), None)
            .await
    }

    /// Read one asset at one exact revision.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset or revision is not readable, or the request fails.
    pub async fn revision(
        &self,
        id: &AnalyticsAssetId,
        revision: u32,
    ) -> Result<AnalyticsAsset, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(
                Method::GET,
                &Self::path(id, &format!("/revisions/{revision}")),
                None,
            )
            .await
    }

    /// List the page of one asset's revisions `query` names, newest first;
    /// follow `next_cursor` as `after` for the next page.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset is not readable, `after` is not a
    /// cursor of this asset's revisions, or the request fails.
    pub async fn revisions(
        &self,
        id: &AnalyticsAssetId,
        query: &AssetPageQuery,
    ) -> Result<AssetRevisionList, WyrdError> {
        self.page(id, "/revisions", query).await
    }

    /// Save a new immutable revision from `request.base_revision`.
    ///
    /// # Errors
    /// Returns a Wyrd error when the base is stale (`WYRD_ANALYTICS_409_REVISION_CONFLICT`, with `details.current_revision`), the asset is archived, the caller cannot edit it, the definition is invalid, or the request fails.
    pub async fn update(
        &self,
        id: &AnalyticsAssetId,
        request: &UpdateAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdError> {
        self.client
            .http
            .request_json(Method::PUT, &Self::path(id, ""), Some(request))
            .await
    }

    /// Copy one readable revision into a new asset the caller maintains.
    ///
    /// # Errors
    /// Returns a Wyrd error when the source is not readable, the target association needs Card write, or the request fails.
    pub async fn copy(
        &self,
        id: &AnalyticsAssetId,
        request: &CopyAnalyticsAssetRequest,
    ) -> Result<AnalyticsAsset, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, &Self::path(id, "/copy"), Some(request))
            .await
    }

    /// Archive one asset: nothing new may place it, existing pins keep working.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller cannot edit the asset, or the request fails.
    pub async fn archive(&self, id: &AnalyticsAssetId) -> Result<AnalyticsAssetSummary, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::POST, &Self::path(id, "/archive"), None)
            .await
    }

    /// List the page of readable references to one asset `query` names,
    /// with how many references in unreadable assets are hidden; follow
    /// `next_cursor` as `after` for the next page.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset is not readable, `after` is not a
    /// cursor of this asset's references, or the request fails.
    pub async fn references(
        &self,
        id: &AnalyticsAssetId,
        query: &AssetPageQuery,
    ) -> Result<AssetReferenceList, WyrdError> {
        self.page(id, "/references", query).await
    }

    /// Read one page of the asset collection at `suffix`.
    ///
    /// # Errors
    /// Returns a Wyrd error when the server refuses the page or the request
    /// fails.
    ///
    /// # Panics
    /// Never in practice: a query of one optional string always URL-encodes.
    async fn page<T: serde::de::DeserializeOwned>(
        &self,
        id: &AnalyticsAssetId,
        suffix: &str,
        query: &AssetPageQuery,
    ) -> Result<T, WyrdError> {
        let query = serde_urlencoded::to_string(query)
            .expect("a page query of one optional string always URL-encodes");
        self.client
            .http
            .request_json::<(), _>(
                Method::GET,
                &Self::path(id, &format!("{suffix}?{query}")),
                None,
            )
            .await
    }

    /// Show who may use one asset's definition, with the page of its grants
    /// `query` names; follow `next_cursor` as `after` for the next page.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset is not readable, `after` is not a
    /// returned cursor, or the request fails.
    ///
    /// # Panics
    /// Never in practice: a query of one optional string always URL-encodes.
    pub async fn access(
        &self,
        id: &AnalyticsAssetId,
        query: &ListAssetAccessQuery,
    ) -> Result<AssetAccessList, WyrdError> {
        let query = serde_urlencoded::to_string(query)
            .expect("an access page query of one optional string always URL-encodes");
        self.client
            .http
            .request_json::<(), _>(
                Method::GET,
                &Self::path(id, &format!("/access?{query}")),
                None,
            )
            .await
    }

    /// Grant an account or group access to one library asset.
    ///
    /// # Errors
    /// Returns a Wyrd error when a referenced asset is private to the recipient (`WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY`), the caller cannot manage access, the subject is unknown, or the request fails.
    pub async fn grant(
        &self,
        id: &AnalyticsAssetId,
        request: &GrantAssetAccessRequest,
    ) -> Result<AssetAccessList, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, &Self::path(id, "/access"), Some(request))
            .await
    }

    /// Revoke one explicit grant.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller cannot manage access, the binding is not a grant on the asset, or the request fails.
    pub async fn revoke(
        &self,
        id: &AnalyticsAssetId,
        binding: &RoleBindingId,
    ) -> Result<AssetAccessList, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(
                Method::DELETE,
                &Self::path(id, &format!("/access/{binding}")),
                None,
            )
            .await
    }

    /// Reassign who maintains one asset.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller cannot manage access, the account is unknown, or the request fails.
    pub async fn set_maintainer(
        &self,
        id: &AnalyticsAssetId,
        request: &SetMaintainerRequest,
    ) -> Result<AnalyticsAssetSummary, WyrdError> {
        self.client
            .http
            .request_json(Method::PUT, &Self::path(id, "/maintainer"), Some(request))
            .await
    }

    /// Run one saved or draft query or chart as the caller.
    ///
    /// A data refusal or failure is the returned outcome, not an error.
    ///
    /// # Errors
    /// Returns a Wyrd error when the target is invalid or unreadable, or the request fails.
    pub async fn execute(
        &self,
        request: &ExecuteAnalyticsRequest,
    ) -> Result<AnalyticsExecution, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, "/v1/analytics/execute", Some(request))
            .await
    }

    /// Run one dashboard revision's visible panels as the caller, each panel
    /// with its own outcome.
    ///
    /// # Errors
    /// Returns a Wyrd error when the dashboard is unreadable, a variable is undeclared or mistyped, or the request fails.
    pub async fn execute_dashboard(
        &self,
        id: &AnalyticsAssetId,
        request: &ExecuteDashboardRequest,
    ) -> Result<DashboardExecution, WyrdError> {
        self.client
            .http
            .request_json(
                Method::POST,
                &format!("/v1/analytics/dashboards/{id}/execute"),
                Some(request),
            )
            .await
    }

    /// Run one unsaved dashboard definition's panels as the caller, each
    /// panel with its own outcome; nothing is stored.
    ///
    /// # Errors
    /// Returns a Wyrd error when the definition is invalid, a scoped Service is unreadable, a variable is undeclared or mistyped, or the request fails.
    pub async fn execute_dashboard_definition(
        &self,
        request: &ExecuteDashboardDefinitionRequest,
    ) -> Result<DashboardExecution, WyrdError> {
        self.client
            .http
            .request_json(
                Method::POST,
                "/v1/analytics/dashboards/execute",
                Some(request),
            )
            .await
    }

    /// Read the caller's personal Home: the selected dashboard at its current
    /// revision, or `dashboard: None` when Home shows its defaults. Never
    /// writes.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selected dashboard no longer exists or
    /// is unreadable, or the request fails.
    pub async fn home(&self) -> Result<AnalyticsHome, WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::GET, "/v1/analytics/home", None)
            .await
    }

    /// Select one readable, unassociated, unarchived dashboard as the
    /// caller's personal Home. Selecting the current one again changes
    /// nothing and grants nothing on the dashboard.
    ///
    /// # Errors
    /// Returns a Wyrd error when the asset is unreadable, not a dashboard,
    /// Service-associated or archived, or the request fails.
    pub async fn select_home(&self, dashboard_id: &AnalyticsAssetId) -> Result<(), WyrdError> {
        self.client
            .http
            .request_json(
                Method::PUT,
                "/v1/analytics/home",
                Some(&SelectAnalyticsHomeRequest {
                    dashboard_id: *dashboard_id,
                }),
            )
            .await
    }

    /// Clear the caller's personal Home selection; no dashboard is deleted.
    ///
    /// # Errors
    /// Returns a Wyrd error when the request fails.
    pub async fn reset_home(&self) -> Result<(), WyrdError> {
        self.client
            .http
            .request_json::<(), _>(Method::DELETE, "/v1/analytics/home", None)
            .await
    }
}
